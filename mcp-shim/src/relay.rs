//! One routing owner linearizes host dispatch and cutover. A candidate can
//! receive only the original handshake and a private catalog request.
use std::{
    collections::HashMap,
    ffi::OsString,
    mem,
    path::PathBuf,
    sync::mpsc::{self, RecvTimeoutError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;

use crate::{
    frame::{Frame, INLINE},
    protocol::{self, Envelope, Id, Intent},
    store::{Record, Store},
    worker::{self, Delivery, Engine, Event, Events, Input, Output},
};

const POLL: Duration = Duration::from_secs(1);
const WARMUP: Duration = Duration::from_secs(10);
const PENDING_LIMIT: usize = 1024;

enum Pending {
    Initialize,
    Discover(Option<String>),
    List,
    Other,
}

struct Handshake {
    id: Id,
    initialize: Vec<u8>,
    identity: Option<String>,
    initialized: Vec<u8>,
    hello: Option<Value>,
    view: Option<Value>,
    probe: Id,
}

impl Handshake {
    fn new(id: Id, initialize: Vec<u8>, identity: Option<String>) -> Self {
        let mut probe = Id::Text("fastsh-private-tools".to_owned());
        if probe == id {
            probe = Id::Text("fastsh-private-tools-2".to_owned());
        }
        Self {
            id,
            initialize,
            identity,
            initialized: vec![],
            hello: None,
            view: None,
            probe,
        }
    }

    fn finish_and_probe(&self) -> Input {
        let mut bytes = self.initialized.clone();
        bytes.extend_from_slice(&protocol::probe(&self.probe));
        Input::private(bytes)
    }
}

struct PrivateProbe {
    hold: Option<Input>,
    deadline: Instant,
}

#[derive(PartialEq)]
enum Phase {
    Initialize,
    Tools,
    Ready,
}

struct Candidate {
    engine: Engine,
    record: Record,
    phase: Phase,
    deadline: Instant,
}

impl Candidate {
    fn receive(&mut self, head: &Envelope, frame: &Frame, original: &Handshake) -> Result<()> {
        ensure!(
            head.result,
            "candidate did not return a successful control response"
        );
        let body = frame.control_result()?;
        match self.phase {
            Phase::Initialize => {
                ensure!(
                    head.id.as_ref() == Some(&original.id)
                        && Some(&protocol::hello(body)?) == original.hello.as_ref(),
                    "incompatible handshake"
                );
                self.engine.send(original.finish_and_probe())?;
                self.phase = Phase::Tools;
            }
            Phase::Tools => {
                ensure!(
                    head.id.as_ref() == Some(&original.probe),
                    "unexpected candidate response ID"
                );
                protocol::compatible(
                    original.view.as_ref().context("missing original catalog")?,
                    &body,
                )?;
                self.phase = Phase::Ready;
            }
            Phase::Ready => bail!("unexpected candidate output"),
        }
        Ok(())
    }
}

struct Relay<'a> {
    store: Store,
    args: &'a [OsString],
    events: Events,
    output: Output,
    serving: Engine,
    pending: HashMap<Id, Pending>,
    writing: Option<Id>,
    deferred: Option<Input>,
    discovered: Option<String>,
    handshake: Option<Handshake>,
    probe: Option<PrivateProbe>,
    pinned: bool,
    checking: bool,
    candidate: Option<Candidate>,
    latest_seen: u64,
    waiting: Option<u64>,
    next_tag: u64,
    next_poll: Instant,
    retiring: Vec<JoinHandle<()>>,
}

impl Relay<'_> {
    fn retire(&mut self, engine: Engine) {
        self.retiring.retain(|task| !task.is_finished());
        self.retiring.push(thread::spawn(move || drop(engine)));
    }

    fn reject(&mut self, reason: &str) {
        if let Some(candidate) = self.candidate.take() {
            self.retire(candidate.engine);
        }
        eprintln!("fastsh shim: {reason}; keeping current engine");
    }

    fn pin(&mut self, reason: &str) {
        if !self.pinned {
            self.pinned = true;
            if let Some(candidate) = self.candidate.take() {
                self.retire(candidate.engine);
            }
            eprintln!("fastsh shim: {reason}; pinned until reconnect");
        }
    }

    fn dispatch(&mut self, input: Input) -> Result<()> {
        let (id, intent) = protocol::classify(&input.bytes)?;
        if let Some(key) = &id {
            if self.writing.as_ref() == Some(key) {
                // A client may have consumed the reply just before the writer
                // reported flush. Do not misclassify that race as a duplicate.
                self.deferred = Some(input);
                return Ok(());
            }
            ensure!(
                self.pending.len() < PENDING_LIMIT && !self.pending.contains_key(key),
                "too many requests or duplicate outstanding ID"
            );
            ensure!(
                self.probe.is_none() || self.handshake.as_ref().is_none_or(|h| &h.probe != key),
                "ID already in use by a private control request"
            );
        }
        let mut kind = Pending::Other;
        match intent {
            Intent::Cancel(target) if id.is_none() => {
                // rmcp can swallow a cancelled reply. A notification is not
                // settlement: keep the original ID pending until a real terminal
                // reply has been flushed, even if that never happens.
                if !self.pending.contains_key(&target) || self.writing.as_ref() == Some(&target) {
                    input.finish();
                    return Ok(());
                }
            }
            Intent::Start => self.pin("session.start forwarded"),
            Intent::Initialize(identity) => {
                if let Some(key) = &id {
                    if self.handshake.is_some() || input.bytes.len() > INLINE {
                        self.pin("non-replayable handshake");
                    } else {
                        self.handshake =
                            Some(Handshake::new(key.clone(), input.bytes.clone(), identity));
                        kind = Pending::Initialize;
                    }
                }
            }
            Intent::Initialized if id.is_none() => {
                if !self.pinned {
                    let ready = self
                        .pending
                        .keys()
                        .all(|key| Some(key) == self.writing.as_ref());
                    if let Some(h) = self.handshake.as_mut() {
                        if ready
                            && h.hello.is_some()
                            && h.initialized.is_empty()
                            && input.bytes.len() <= INLINE
                        {
                            h.initialized.clone_from(&input.bytes);
                            self.serving.send(h.finish_and_probe())?;
                            // The host reader is held only during this bootstrap
                            // probe. No user ID can race the internal request.
                            self.probe = Some(PrivateProbe {
                                hold: Some(input),
                                deadline: Instant::now() + WARMUP,
                            });
                            return Ok(());
                        }
                        self.pin("non-replayable initialization");
                    }
                }
            }
            Intent::Discover(info) if self.handshake.is_none() => kind = Pending::Discover(info),
            Intent::Ping | Intent::Discover(_) => {}
            _ => {
                if id.is_some()
                    && self
                        .handshake
                        .as_ref()
                        .is_none_or(|h| h.initialized.is_empty())
                {
                    self.pin("no replayable initialize");
                }
                if matches!(intent, Intent::List) {
                    kind = Pending::List;
                }
            }
        }
        if let Some(id) = id {
            self.pending.insert(id, kind);
        }
        self.serving.send(input)
    }

    fn active_reply(&mut self, head: Envelope, mut delivery: Delivery) -> Result<()> {
        let Some(id) = head.id else {
            if head.method.as_deref() == Some("notifications/tools/list_changed") {
                self.pin("engine changed its catalog");
                delivery.finish();
                return Ok(());
            }
            return self
                .output
                .send((None, delivery))
                .map_err(|_| anyhow::anyhow!("stdout closed"));
        };
        if self.probe.is_some() && self.handshake.as_ref().is_some_and(|h| h.probe == id) {
            let mut probe = self.probe.take().context("missing private probe")?;
            let result = delivery.frame.control_result().and_then(|list| {
                protocol::compatible(&list, &list)?;
                Ok(list)
            });
            if let Ok(view) = result {
                self.handshake.as_mut().context("missing handshake")?.view = Some(view);
            } else {
                self.pin("catalog unavailable");
            }
            delivery.finish();
            if let Some(input) = probe.hold.take() {
                input.finish();
            }
            return Ok(());
        }
        match self.pending.get(&id).context("reply to unknown request")? {
            Pending::Initialize => {
                let h = self
                    .handshake
                    .as_mut()
                    .context("missing initialize request")?;
                h.hello = delivery
                    .frame
                    .control_result()
                    .and_then(protocol::hello)
                    .ok();
                if h.hello.is_none() || (self.discovered.is_some() && self.discovered != h.identity)
                {
                    self.pin("cannot reproduce client identity or handshake");
                }
            }
            Pending::Discover(info) if head.result => {
                // A failed pre-init discover never selects a lifecycle. A
                // successful one can populate fastsh's first clientInfo cache.
                if let Some(info) = info {
                    self.discovered.get_or_insert_with(|| info.clone());
                } else {
                    self.pin("unknown bootstrap identity");
                }
            }
            Pending::List if head.result && self.serving.tag != 0 => {
                let view = self
                    .handshake
                    .as_ref()
                    .and_then(|h| h.view.as_ref())
                    .context("missing tool view")?;
                if delivery.frame.control_result().as_ref().ok() != Some(view) {
                    delivery.frame.replace_list(&id, view)?;
                }
            }
            _ => {}
        }
        self.writing = Some(id.clone());
        self.output
            .send((Some(id), delivery))
            .map_err(|_| anyhow::anyhow!("stdout closed"))
    }

    fn event(&mut self, event: Event) -> Result<bool> {
        match event {
            Event::Input(input) => self.dispatch(input)?,
            Event::Eof(result) => {
                result?;
                return Ok(false);
            }
            Event::Verified(record, path) => {
                self.checking = false;
                if !self.pinned && self.warm(record, path).is_err() {
                    self.reject("candidate verification or launch failed");
                }
            }
            Event::Lost(tag) if tag == self.serving.tag => {
                bail!("serving engine stopped; outstanding results unknown; no calls replayed")
            }
            Event::Lost(tag) => {
                if self.candidate.as_ref().is_some_and(|c| c.engine.tag == tag) {
                    self.reject("candidate stopped or sent an invalid frame");
                }
            }
            Event::Reply(tag, head, delivery) if tag == self.serving.tag => {
                self.active_reply(head, delivery)?
            }
            Event::Reply(tag, head, delivery) => {
                if let Some(candidate) = self.candidate.as_mut().filter(|c| c.engine.tag == tag) {
                    let h = self.handshake.as_ref().context("missing handshake")?;
                    if candidate.receive(&head, &delivery.frame, h).is_err() {
                        self.reject("candidate control or compatibility check failed");
                    }
                }
                // Candidate and retired worker frames never reach stdout.
                delivery.finish();
            }
            Event::Flushed(id, delivery) => {
                if let Some(key) = id {
                    ensure!(
                        self.writing.take() == Some(key.clone())
                            && self.pending.remove(&key).is_some(),
                        "unexpected stdout acknowledgment"
                    );
                }
                delivery.finish();
                if let Some(input) = self.deferred.take() {
                    self.dispatch(input)?;
                }
            }
            Event::OutputFailed => bail!("host stdout closed"),
        }
        Ok(true)
    }

    fn warm(&mut self, record: Record, path: Result<PathBuf>) -> Result<()> {
        let h = self.handshake.as_ref().context("missing handshake")?;
        let tag = self.next_tag;
        self.next_tag += 1;
        let engine = Engine::start(&path?, tag, self.args, self.store.0.clone(), &self.events)?;
        engine.send(Input::private(h.initialize.clone()))?;
        self.candidate = Some(Candidate {
            engine,
            record,
            phase: Phase::Initialize,
            deadline: Instant::now() + WARMUP,
        });
        Ok(())
    }

    fn poll(&mut self, idle: bool) {
        let Ok(record) = self.store.desired() else {
            return;
        };
        if record.revision <= self.latest_seen {
            return;
        }
        if !idle {
            if self.waiting != Some(record.revision) {
                eprintln!(
                    "fastsh shim: revision {} waiting for pending requests and stdout",
                    record.revision
                );
                self.waiting = Some(record.revision);
            }
            return;
        }
        self.waiting = None;
        self.latest_seen = record.revision;
        self.checking = true;
        let store = self.store.clone();
        let events = self.events.clone();
        thread::spawn(move || {
            let result = store.verified(&record);
            let _ = events.send(Event::Verified(record, result));
        });
    }

    fn tick(&mut self) -> Result<Duration> {
        let now = Instant::now();
        if let Some(probe) = &mut self.probe {
            if now >= probe.deadline {
                if let Some(input) = probe.hold.take() {
                    input.finish();
                    self.pin("initial catalog probe timed out");
                }
            }
        }
        if self.pinned || self.handshake.as_ref().is_none_or(|h| h.view.is_none()) {
            return Ok(POLL);
        }

        let idle = self.pending.is_empty() && self.serving.quiet();
        if let Some(candidate) = &mut self.candidate {
            if now >= candidate.deadline {
                if candidate.phase == Phase::Ready && !idle {
                    // Do not leave a standby process resident across a long
                    // operation. Recheck only when the serving engine is idle.
                    self.latest_seen = candidate.record.revision - 1;
                }
                self.reject("candidate did not reach a quiet handoff");
            } else if candidate.phase == Phase::Ready && idle && candidate.engine.quiet() {
                ensure!(
                    self.serving.alive()?,
                    "serving engine stopped before handoff"
                );
                if !matches!(candidate.engine.alive(), Ok(true))
                    || self.store.promote(&candidate.record).is_err()
                {
                    self.reject("candidate stopped or was superseded");
                } else {
                    let ready = self.candidate.take().context("missing ready worker")?;
                    let old = mem::replace(&mut self.serving, ready.engine);
                    self.retire(old);
                    eprintln!("fastsh shim: serving revision {}", ready.record.revision);
                }
            } else if candidate.phase == Phase::Ready && self.pending.is_empty() {
                return Ok(Duration::from_millis(10));
            }
        } else if !self.checking && now >= self.next_poll {
            self.next_poll = now + POLL;
            self.poll(idle);
        }
        Ok(POLL)
    }
}

impl Drop for Relay<'_> {
    fn drop(&mut self) {
        for task in self.retiring.drain(..) {
            let _ = task.join();
        }
    }
}

pub fn serve(store: Store, args: &[OsString]) -> Result<()> {
    let active = store.active()?;
    let path = store.verified(&active)?;
    let (events, rx) = mpsc::sync_channel(8);
    let serving = Engine::start(&path, 0, args, store.0.clone(), &events)?;
    let output = worker::host(&events);
    let mut relay = Relay {
        store,
        args,
        events,
        output,
        serving,
        pending: HashMap::new(),
        writing: None,
        deferred: None,
        discovered: None,
        handshake: None,
        probe: None,
        pinned: false,
        checking: false,
        candidate: None,
        latest_seen: active.revision,
        waiting: None,
        next_tag: 1,
        next_poll: Instant::now(),
        retiring: vec![],
    };
    loop {
        let delay = relay.tick()?;
        match rx.recv_timeout(delay) {
            Ok(event) => {
                if !relay.event(event)? {
                    return Ok(());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("worker events closed"),
        }
    }
}
