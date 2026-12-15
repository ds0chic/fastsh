//! Blocking pipes have their own pumps. One outstanding frame per reader;
//! the router never waits for a worker to consume stdin or the host to read.
use std::{
    ffi::OsString,
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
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

// There is one movable return token per pump, and no spare sender in
// the waiting reader. Passing it back with the buffer reuses the channel
// for the next frame. A dropped frame still disconnects a blocked reader.
type Recycled = (Vec<u8>, ReturnBuffer);

struct ReturnBuffer(SyncSender<Recycled>);

impl ReturnBuffer {
    fn pair() -> (Self, Receiver<Recycled>) {
        let (send, receive) = mpsc::sync_channel(1);
        (Self(send), receive)
    }

    fn finish(self, bytes: Vec<u8>) {
        // One token permits at most one queued return. Never block a writer,
        // including during teardown if the reader has already gone away.
        let next = Self(self.0.clone());
        let _ = self.0.try_send((bytes, next));
    }
}

pub struct Input {
    pub bytes: Vec<u8>,
    ack: Option<ReturnBuffer>,
}

impl Input {
    pub fn private(bytes: Vec<u8>) -> Self {
        Self { bytes, ack: None }
    }
    pub fn finish(self) {
        if let Some(ack) = self.ack {
            ack.finish(self.bytes);
        }
    }
}

pub struct Delivery {
    pub frame: Frame,
    ack: ReturnBuffer,
}

impl Delivery {
    pub fn finish(self) {
        self.ack.finish(self.frame.recycle());
    }
}

pub fn host(events: &Events) -> Output {
    let tx = events.clone();
    thread::spawn(move || {
        let read = || -> Result<()> {
            let mut stdin = io::stdin().lock();
            let mut bytes = Vec::new();
            let (mut ack, recycle) = ReturnBuffer::pair();
            while frame::request(&mut stdin, &mut bytes)? {
                let msg = Input {
                    bytes,
                    ack: Some(ack),
                };
                if tx.send(Event::Input(msg)).is_err() {
                    return Ok(());
                }
                let Ok((buf, next)) = recycle.recv() else {
                    return Ok(());
                };
                bytes = buf;
                ack = next;
            }
            Ok(())
        };
        let _ = tx.send(Event::Eof(read()));
    });
    let (out, replies) = mpsc::sync_channel::<(Option<Id>, Delivery)>(1);
    let tx = events.clone();
    thread::spawn(move || {
        for (id, mut delivery) in replies {
            if delivery.frame.forward(&mut io::stdout().lock()).is_err() {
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
                let (mut ack, recycle) = ReturnBuffer::pair();
                loop {
                    let Some(mut frame) = Frame::receive(&mut reader, bytes, &dir, &dirty)? else {
                        return Ok(());
                    };
                    let header = frame.inspect()?;
                    let buffered = !reader.buffer().is_empty();
                    let delivery = Delivery { frame, ack };
                    if tx.send(Event::Reply(tag, header, delivery)).is_err() {
                        return Ok(());
                    }
                    let Ok((buf, next)) = recycle.recv() else {
                        return Ok(());
                    };
                    bytes = buf;
                    ack = next;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_the_channel_then_disconnects_with_dropped_token() {
        let (mut ack, receive) = ReturnBuffer::pair();
        let mut bytes = vec![1, 2, 3];
        let original = bytes.as_ptr();
        for _ in 0..64 {
            ack.finish(bytes);
            (bytes, ack) = receive.try_recv().expect("one returned buffer and token");
            assert_eq!(bytes.as_ptr(), original);
        }
        drop(ack);
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn discarded_owner_does_not_hold_the_reader_open() {
        let (ack, receive) = ReturnBuffer::pair();
        let input = Input {
            bytes: b"ordinary line\n".to_vec(),
            ack: Some(ack),
        };
        drop(input);
        assert!(matches!(
            receive.recv_timeout(Duration::from_secs(1)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn completing_after_reader_exit_does_not_block() {
        let (ack, receive) = ReturnBuffer::pair();
        drop(receive);
        ack.finish(Vec::new());
    }
}
