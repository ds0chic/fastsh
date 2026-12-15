//! Blocking pipes have their own pumps. One outstanding frame per reader;
//! the router never waits for a worker to consume stdin or the host to read.
use std::{
    ffi::OsString,
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Sender, SyncSender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};

use crate::{
    frame::{self, Frame},
    protocol::{Envelope, Id},
    store::Record,
};

pub type Events = SyncSender<Event>;
pub type Output = SyncSender<(Option<Id>, Delivery)>;

pub enum Event {
    Input(Input),
    Eof(Result<()>),
    Verified(Record, Result<PathBuf>),
    Reply(u64, Envelope, Delivery),
    Closed(u64, Result<()>),
    WriteFailed(u64),
    Flushed(Option<Id>, Delivery),
    OutputFailed,
}

pub struct Input {
    pub bytes: Vec<u8>,
    ack: Option<Sender<Vec<u8>>>,
}

impl Input {
    pub fn private(bytes: Vec<u8>) -> Self {
        Self { bytes, ack: None }
    }
    pub fn finish(self) {
        if let Some(tx) = self.ack {
            let _ = tx.send(self.bytes);
        }
    }
}

pub struct Delivery {
    pub frame: Frame,
    ack: Sender<Vec<u8>>,
}

impl Delivery {
    pub fn finish(self) {
        let _ = self.ack.send(self.frame.recycle());
    }
}

pub fn host(events: &Events) -> Output {
    let tx = events.clone();
    thread::spawn(move || {
        let read = || -> Result<()> {
            let mut stdin = io::stdin().lock();
            let mut bytes = Vec::new();
            while frame::request(&mut stdin, &mut bytes)? {
                let (ack, recycle) = mpsc::channel();
                let msg = Input {
                    bytes,
                    ack: Some(ack),
                };
                if tx.send(Event::Input(msg)).is_err() {
                    return Ok(());
                }
                let Ok(buf) = recycle.recv() else {
                    return Ok(());
                };
                bytes = buf;
            }
            Ok(())
        };
        let _ = tx.send(Event::Eof(read()));
    });
    let (out, replies) = mpsc::sync_channel::<(Option<Id>, Delivery)>(1);
    let tx = events.clone();
    thread::spawn(move || {
        // This MCP connection has exactly one stdout writer. Frame::forward
        // still flushes each complete frame before the router settles its ID.
        let mut stdout = io::stdout().lock();
        for (id, mut delivery) in replies {
            if delivery.frame.forward(&mut stdout).is_err() {
                let _ = tx.send(Event::OutputFailed);
                break;
            }
            if tx.send(Event::Flushed(id, delivery)).is_err() {
                break;
            }
        }
    });
    out
}

pub struct Engine {
    pub tag: u64,
    child: Child,
    input: Option<SyncSender<Input>>,
    writes: Arc<AtomicUsize>,
    dirty: Arc<AtomicBool>,
    #[cfg(windows)]
    _job: Option<std::os::windows::io::OwnedHandle>,
}

impl Engine {
    pub fn start(
        path: &Path,
        tag: u64,
        args: &[OsString],
        dir: PathBuf,
        events: &Events,
    ) -> Result<Self> {
        let child = Command::new(path)
            .arg("mcp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let (input, tasks) = mpsc::sync_channel::<Input>(2);
        let mut engine = Self {
            tag,
            child,
            input: Some(input),
            writes: Arc::new(AtomicUsize::new(0)),
            dirty: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            _job: None,
        };
        #[cfg(windows)]
        {
            engine._job = Some(crate::windows::contain(&engine.child)?);
        }

        let mut pipe = engine.child.stdin.take().context("worker stdin")?;
        let mut reader = BufReader::with_capacity(
            64 * 1024,
            engine.child.stdout.take().context("worker stdout")?,
        );
        let tx = events.clone();
        let writes = engine.writes.clone();
        thread::spawn(move || {
            for task in tasks {
                if pipe
                    .write_all(&task.bytes)
                    .and_then(|_| pipe.flush())
                    .is_err()
                {
                    drop(pipe);
                    let _ = tx.send(Event::WriteFailed(tag));
                    return;
                }
                writes.fetch_sub(1, Ordering::Release);
                task.finish();
            }
        });
        let tx = events.clone();
        let dirty = engine.dirty.clone();
        thread::spawn(move || {
            let mut read = || -> Result<()> {
                let mut bytes = vec![];
                loop {
                    let Some(mut frame) = Frame::receive(&mut reader, bytes, &dir, &dirty)? else {
                        return Ok(());
                    };
                    let header = frame.inspect()?;
                    let buffered = !reader.buffer().is_empty();
                    let (ack, recycle) = mpsc::channel();
                    let delivery = Delivery { frame, ack };
                    if tx.send(Event::Reply(tag, header, delivery)).is_err() {
                        return Ok(());
                    }
                    let Ok(buf) = recycle.recv() else {
                        return Ok(());
                    };
                    bytes = buf;
                    dirty.store(buffered, Ordering::Release);
                }
            };
            let _ = tx.send(Event::Closed(tag, read()));
        });
        Ok(engine)
    }

    pub fn send(&self, input: Input) -> Result<()> {
        self.writes.fetch_add(1, Ordering::Release);
        ensure!(
            self.input
                .as_ref()
                .context("closing")?
                .try_send(input)
                .is_ok(),
            "worker unavailable"
        );
        Ok(())
    }

    pub fn close_input(&mut self) {
        // Dropping the last sender lets the writer finish its queued frames,
        // then drop the only child-stdin handle.
        self.input.take();
    }

    pub fn quiet(&self) -> bool {
        self.writes.load(Ordering::Acquire) == 0 && !self.dirty.load(Ordering::Acquire)
    }

    pub fn alive(&mut self) -> Result<bool> {
        Ok(self.child.try_wait()?.is_none())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.close_input();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
