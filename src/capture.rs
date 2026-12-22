//! Bounded byte capture shared by direct builtins, shell pipes and Win32 IOCP.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const MAX_PIPE_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// Limit for commands that need their whole piped input in memory.
pub(crate) const MAX_PIPED_INPUT_BYTES: usize = 256 * 1024 * 1024;

/// Buffers piped input, failing instead of exhausting memory or using a prefix.
pub(crate) fn read_piped_input(reader: &mut (impl Read + ?Sized), buf: &mut Vec<u8>) -> io::Result<usize> {
    read_input_with_limit(reader, buf, MAX_PIPED_INPUT_BYTES)
}

fn read_input_with_limit(
    reader: &mut (impl Read + ?Sized),
    buf: &mut Vec<u8>,
    limit: usize,
) -> io::Result<usize> {
    let read = reader.take(limit as u64 + 1).read_to_end(buf)?;
    check_len(read, limit)?;
    Ok(read)
}

/// The same limit, for a caller that collects piped input piece by piece.
pub(crate) fn check_piped_len(len: usize) -> io::Result<()> {
    check_len(len, MAX_PIPED_INPUT_BYTES)
}

/// Piped input under the same limit, for a filter whose output is collected as well.
pub(crate) struct LimitedInput<R> {
    reader: R,
    read: usize,
}

impl<R: Read> LimitedInput<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self { reader, read: 0 }
    }
}

impl<R: Read> Read for LimitedInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.reader.read(buf)?;
        self.read += read;
        check_piped_len(self.read)?;
        Ok(read)
    }
}

/// Piped input in blocks of whole lines, each handed out as soon as it arrives.
/// Only the last block can lack its newline.
pub(crate) struct LineBlocks<R> {
    reader: R,
    /// The block handed out last, then the start of a line still to be completed.
    buf: Vec<u8>,
    block_len: usize,
}

impl<R: Read> LineBlocks<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self { reader, buf: Vec::new(), block_len: 0 }
    }

    /// Waits for the next block. `None` is the end of the input. Also returns the
    /// start of the next line, as far as it has arrived.
    pub(crate) fn next(&mut self) -> io::Result<Option<(&[u8], &[u8])>> {
        self.buf.drain(..self.block_len);
        self.block_len = 0;
        loop {
            let len = self.buf.len();
            check_piped_len(len)?; // A line that never ends.
            self.buf.resize(len + 64 * 1024, 0);
            let read = self.reader.read(&mut self.buf[len..]);
            self.buf.truncate(len + *read.as_ref().unwrap_or(&0));
            match read {
                Ok(0) => self.block_len = len,
                Ok(_) => match memchr::memrchr(b'\n', &self.buf[len..]) {
                    Some(at) => self.block_len = len + at + 1,
                    None => continue,
                },
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            return Ok((self.block_len > 0).then(|| self.buf.split_at(self.block_len)));
        }
    }

    /// The current block and everything after it, for input that cannot be split.
    pub(crate) fn read_rest(&mut self) -> io::Result<Vec<u8>> {
        self.block_len = 0;
        let mut all = std::mem::take(&mut self.buf);
        read_piped_input(&mut self.reader, &mut all)?;
        check_piped_len(all.len())?;
        Ok(all)
    }
}

fn check_len(len: usize, limit: usize) -> io::Result<()> {
    if len > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("piped input exceeds {limit} bytes; write it to a file or filter it first"),
        ));
    }
    Ok(())
}

/// Loss observed at any capture boundary during a command. Never insert
/// warning text into an intermediate stream or into redirected stdout.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TruncatedStreams {
    pub stdout: bool,
    pub stderr: bool,
}

impl TruncatedStreams {
    pub(crate) fn append_warning(self, stderr: &mut String) {
        let streams = match (self.stdout, self.stderr) {
            (false, false) => return,
            (true, false) => "stdout",
            (false, true) => "stderr",
            (true, true) => "stdout and stderr",
        };
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        let _ = writeln!(
            stderr,
            "[fastsh: {streams} truncated at {MAX_PIPE_CAPTURE_BYTES} bytes per stream; output is incomplete]"
        );
    }
}

/// Retain a prefix, but consume every chunk so producers can drain to EOF.
pub(crate) struct CappedWriter {
    buf: Vec<u8>,
    cap: usize,
    truncated: bool,
}

impl CappedWriter {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
            truncated: false,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        let take = chunk.len().min(self.cap - self.buf.len());
        self.buf.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            self.truncated = true;
        }
    }

    #[cfg(test)]
    fn into_raw_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Before decoding, discard only a partial UTF-8 suffix caused by the cap.
    /// Invalid bytes elsewhere must still reach the legacy/binary decoder.
    pub(crate) fn into_vec(mut self) -> Vec<u8> {
        // A partial UTF-8 code point cannot end in ASCII. Avoid validating
        // the entire capture for the common case of a truncated plain log.
        if self.truncated && self.buf.last().is_some_and(|byte| !byte.is_ascii()) {
            if let Err(err) = std::str::from_utf8(&self.buf) {
                if err.error_len().is_none() {
                    self.buf.truncate(err.valid_up_to());
                }
            }
        }
        self.buf
    }

    pub(crate) fn was_truncated(&self) -> bool {
        self.truncated
    }
}

impl Write for CappedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.push(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Chunks queued between the process driver and a slow downstream reader.
const FORWARD_QUEUE_CHUNKS: usize = 64;

// A generic Write cannot be interrupted inside a system call. Keep its
// permit until it really returns, even if the command has stopped waiting.
// Batch concurrency tops out at 32 jobs. Budget a stdout/stderr pair for
// each. Multiple batches or longer pipelines may need more: fail explicitly
// instead of queuing behind a writer that needs this very output drained.
static FORWARD_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);
// Streams of a child that is still running hold a slot for its whole life. They
// have their own budget, so that they can never starve the final writes above.
static STREAM_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);
// Keep two stream pairs warm, not the peak batch thread count.
const MAX_IDLE_WRITERS: usize = 4;
const FORWARD_POLL: Duration = Duration::from_millis(5);
type ForwardJob = Box<dyn FnOnce() + Send>;
static IDLE_WRITERS: parking_lot::Mutex<Vec<SyncSender<ForwardJob>>> =
    parking_lot::const_mutex(Vec::new());

// Reuse a few idle threads for ordinary buffered writes. Each idle mailbox
// is handed to exactly one caller and has room for its job without waiting.
fn submit_forward(mut job: ForwardJob) -> io::Result<()> {
    let idle = IDLE_WRITERS.lock().pop();
    if let Some(idle) = idle {
        return idle.try_send(job).map_err(|_| io::Error::other("forward writer stopped"));
    }
    thread::Builder::new()
        .name("fastsh-forward".into())
        .spawn(move || {
            let (ready, jobs) = sync_channel(1);
            loop {
                job();
                {
                    let mut idle = IDLE_WRITERS.lock();
                    if idle.len() >= MAX_IDLE_WRITERS {
                        return;
                    }
                    idle.push(ready.clone());
                }
                let Ok(next) = jobs.recv() else { return };
                job = next;
            }
        })
        .map(drop)
}

struct ForwardWriter {
    abandoned: Arc<AtomicBool>,
    done: Receiver<io::Result<()>>,
    /// The writer's outcome, once `failed` has seen it.
    result: Option<io::Result<()>>,
}

impl ForwardWriter {
    fn start(
        slot: tokio::sync::SemaphorePermit<'static>,
        mut out: Box<dyn Write + Send>,
        head: Vec<u8>,
        tail: Option<(Receiver<Vec<u8>>, SettleHook)>,
    ) -> io::Result<Self> {
        let abandoned = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&abandoned);
        let (send, done) = sync_channel(1);
        submit_forward(Box::new(move || {
            // One writer owns the buffered prefix and its FIFO tail. Recheck
            // abandonment between short writes as well as between chunks.
            let mut head = Some(head);
            let mut chunks = std::iter::from_fn(|| {
                let Some((rx, settle)) = &tail else { return head.take() };
                let chunk = head.take().or_else(|| {
                    // Settling can take milliseconds: do it once for all that is queued.
                    let mut chunk = rx.recv().ok()?;
                    for more in rx.try_iter().take(FORWARD_QUEUE_CHUNKS) {
                        chunk.extend_from_slice(&more);
                    }
                    Some(chunk)
                })?;
                settle();
                Some(chunk)
            });
            let result: io::Result<()> = chunks.try_for_each(|chunk| {
                let mut rest = chunk.as_slice();
                while !rest.is_empty() {
                    if stop.load(Ordering::Acquire) {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    match out.write(&rest[..rest.len().min(64 * 1024)]) {
                        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                        Ok(n) => rest = &rest[n..],
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            });
            drop(tail);
            drop(out);
            drop(slot);
            let _ = send.send(result);
        }))?;
        Ok(Self { abandoned, done, result: None })
    }

    /// Whether writing has failed for good: the reader has gone or the disk is full.
    fn failed(&mut self) -> bool {
        if self.result.is_none() {
            self.result = self.done.try_recv().ok();
        }
        matches!(self.result, Some(Err(_)))
    }

    fn wait(mut self, stop: &dyn Fn() -> bool) -> io::Result<()> {
        if let Some(result) = self.result.take() {
            return result;
        }
        // Give ready output priority, including partial output on cancellation.
        // Poll the caller's existing stop condition, not a fresh drain timeout.
        loop {
            match self.done.recv_timeout(FORWARD_POLL) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) if stop() => {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("forward writer stopped"));
                }
            }
        }
    }
}

impl Drop for ForwardWriter {
    fn drop(&mut self) {
        self.abandoned.store(true, Ordering::Release);
    }
}

fn final_slot() -> io::Result<tokio::sync::SemaphorePermit<'static>> {
    FORWARD_SLOTS
        .try_acquire()
        .map_err(|_| io::Error::other("too many pending pipe writes"))
}

type SettleHook = Box<dyn Fn() + Send>;
type ForwardStream = (SyncSender<Vec<u8>>, io::Result<ForwardWriter>);

/// How long a running child's output is held before it is streamed.
pub(crate) const FORWARD_HOLD: Duration = Duration::from_millis(100);

/// Lossless hand-off of one child stream to the next pipe or redirect.
///
/// Output is held for a moment, so that a quick command needs only one write and
/// no thread of its own. After `hold`, or beyond `cap`, a writer thread streams it:
/// `ping host | head -3` must not wait for the child to exit, and memory stays
/// bounded without dropping bytes. End of file still arrives only from `finish`,
/// after the caller has invalidated its caches. Before that, `settle` is called
/// ahead of each streamed write, so that the reader finds what the child has
/// written to files so far.
pub(crate) struct ForwardSink {
    out: Option<Box<dyn Write + Send>>,
    buf: Vec<u8>,
    cap: usize,
    stream_at: Instant,
    stop: Box<dyn Fn() -> bool + Send>,
    settle: Option<SettleHook>,
    /// Whether the reader has gone, where that shows without a write.
    reader_gone: Box<dyn Fn() -> bool + Send>,
    #[cfg(windows)]
    pub(crate) ends_producer: bool,
    stream: Option<ForwardStream>,
}

impl ForwardSink {
    /// `stop` reports an abort or timeout. It must unblock `push`, because the
    /// process driver cannot kill the child while it waits for the reader.
    pub(crate) fn new(
        cap: usize,
        hold: Duration,
        out: impl Write + Send + 'static,
        stop: impl Fn() -> bool + Send + 'static,
        settle: impl Fn() + Send + 'static,
    ) -> Self {
        Self {
            out: Some(Box::new(out)),
            buf: Vec::new(),
            cap,
            stream_at: Instant::now() + hold,
            stop: Box::new(stop),
            settle: Some(Box::new(settle)),
            reader_gone: Box::new(|| false),
            #[cfg(windows)]
            ends_producer: false,
            stream: None,
        }
    }

    /// Lets `poll` notice a closed reader while the child is quiet, too.
    #[cfg(unix)]
    pub(crate) fn watch_reader(mut self, gone: impl Fn() -> bool + Send + 'static) -> Self {
        self.reader_gone = Box::new(gone);
        self
    }

    /// Has the process driver end the child once the reader has gone.
    #[cfg(windows)]
    pub(crate) fn end_producer(mut self, end: bool) -> Self {
        self.ends_producer = end;
        self
    }

    fn start_stream(&mut self, slot: io::Result<tokio::sync::SemaphorePermit<'static>>) {
        let (Some(out), Some(settle)) = (self.out.take(), self.settle.take()) else { return };
        let head = std::mem::take(&mut self.buf);
        let (tx, rx) = sync_channel::<Vec<u8>>(FORWARD_QUEUE_CHUNKS);
        let writer = slot.and_then(|slot| ForwardWriter::start(slot, out, head, Some((rx, settle))));
        self.stream = Some((tx, writer));
    }

    /// Streams held output that is due, and reports whether writing has failed,
    /// usually because the reader has closed its end (`| head`). The process
    /// driver calls this regularly, also while the child is quiet.
    pub(crate) fn poll(&mut self) -> bool {
        if self.stream.is_none() && !self.buf.is_empty() && Instant::now() >= self.stream_at {
            // Without a free slot, keep holding: the output is late, not lost.
            if let Ok(slot) = STREAM_SLOTS.try_acquire() {
                self.start_stream(Ok(slot));
            }
        }
        match &mut self.stream {
            Some((_, Ok(writer))) => writer.failed() || (self.reader_gone)(),
            _ => false,
        }
    }

    /// Whether `poll` has something to do before more output arrives.
    #[cfg(windows)]
    pub(crate) fn needs_poll(&self) -> bool {
        self.stream.is_some() || !self.buf.is_empty()
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        if self.stream.is_none() && chunk.len() <= self.cap - self.buf.len() {
            self.buf.extend_from_slice(chunk);
            return;
        }
        if self.stream.is_none() {
            self.start_stream(final_slot());
        }
        let Some((tx, Ok(writer))) = &mut self.stream else { return };
        if writer.abandoned.load(Ordering::Acquire) {
            return;
        }
        let mut pending = chunk.to_vec();
        loop {
            match tx.try_send(pending) {
                // Disconnected: the writer failed, as `poll` tells the driver.
                Ok(()) | Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(chunk)) => {
                    if (self.stop)() {
                        writer.abandoned.store(true, Ordering::Release);
                        return;
                    }
                    pending = chunk;
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    /// Delivers the rest. A reader that closed early (`| head`) is not an error.
    pub(crate) fn finish(self) -> io::Result<()> {
        let writer = match (self.stream, self.out) {
            (Some((tx, writer)), _) => {
                drop(tx);
                writer?
            }
            (None, Some(out)) if !self.buf.is_empty() => {
                ForwardWriter::start(final_slot()?, out, self.buf, None)?
            }
            _ => return Ok(()),
        };
        match writer.wait(&self.stop) {
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Never elapses, so that only the cap or `finish` starts a write.
    const HOLD: Duration = Duration::from_secs(3600);

    #[test]
    fn forward_sink_streams_held_output_and_reports_a_closed_reader() {
        let (mut reader, writer) = io::pipe().unwrap();
        let mut held = ForwardSink::new(1024, HOLD, writer.try_clone().unwrap(), || false, || ());
        held.push(b"held");
        assert!(!held.poll());
        assert!(held.stream.is_none());

        let mut sink = ForwardSink::new(1024, Duration::ZERO, writer, || false, || ());
        assert!(!sink.poll());
        assert!(sink.stream.is_none(), "nothing to stream yet");
        sink.push(b"line\n");
        assert!(!sink.poll());
        let mut line = [0; 5];
        reader.read_exact(&mut line).unwrap(); // Arrives before `finish`.
        assert_eq!(&line, b"line\n");

        drop(reader);
        sink.push(b"more\n");
        let limit = Instant::now() + Duration::from_secs(5);
        while !sink.poll() {
            assert!(Instant::now() < limit, "closed reader not noticed");
            thread::sleep(Duration::from_millis(1));
        }
        sink.push(b"dropped\n");
        sink.finish().unwrap();
    }

    /// A tool rewrites a file, prints its name and keeps running. Whoever reads the
    /// name must not find the old text in a cache that is updated a little later.
    #[test]
    fn forward_sink_settles_caches_before_each_streamed_write() {
        let settled = Arc::new(AtomicUsize::new(0));
        let hook = |settled: &Arc<AtomicUsize>| {
            let settled = Arc::clone(settled);
            move || {
                thread::sleep(Duration::from_millis(10));
                settled.fetch_add(1, Ordering::AcqRel);
            }
        };
        let (mut reader, writer) = io::pipe().unwrap();
        let mut sink = ForwardSink::new(1024, Duration::ZERO, writer, || false, hook(&settled));
        for round in 1..4 {
            sink.push(b"name\n");
            assert!(!sink.poll());
            reader.read_exact(&mut [0; 5]).unwrap();
            assert_eq!(settled.load(Ordering::Acquire), round);
        }
        // A flood shares the wait: one for each chunk would take over ten seconds.
        let started = Instant::now();
        let collector = thread::spawn(move || io::copy(&mut reader, &mut io::sink()).unwrap());
        for _ in 0..1000 {
            sink.push(&[b'x'; 1000]);
        }
        sink.finish().unwrap();
        assert_eq!(collector.join().unwrap(), 1_000_000);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

        // Held output leaves only after the caller has invalidated its caches.
        let mut held = ForwardSink::new(1024, HOLD, io::sink(), || false, || panic!("settled"));
        held.push(b"name\n");
        held.finish().unwrap();
    }

    #[test]
    fn piped_input_over_the_limit_is_an_error_not_a_prefix() {
        for (len, ok) in [(0usize, true), (8, true), (9, false), (100, false)] {
            let data = vec![b'x'; len];
            let mut buf = Vec::new();
            let res = read_input_with_limit(&mut data.as_slice(), &mut buf, 8);
            assert_eq!(res.is_ok(), ok, "len={len}");
            match res {
                Ok(read) => assert_eq!((read, buf), (len, data)),
                Err(err) => assert!(err.to_string().contains("exceeds 8 bytes")),
            }
        }
    }

    #[test]
    fn forward_sink_delivers_every_byte_below_and_above_the_cap() {
        for total in [0usize, 7, 8, 9, 5000] {
            let data: Vec<u8> = (0..total).map(|i| i as u8).collect();
            let (mut reader, writer) = io::pipe().unwrap();
            let collector = thread::spawn(move || {
                let mut got = Vec::new();
                reader.read_to_end(&mut got).unwrap();
                got
            });
            let mut sink = ForwardSink::new(8, HOLD, writer, || false, || ());
            for chunk in data.chunks(3) {
                sink.push(chunk);
            }
            sink.finish().unwrap();
            assert_eq!(collector.join().unwrap(), data, "total={total}");
        }
    }

    #[test]
    fn forward_sink_tolerates_closed_reader_and_reports_other_errors() {
        struct Failing(io::ErrorKind);
        impl Write for Failing {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(self.0.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for cap in [4, 1024] {
            for (kind, ok) in [
                (io::ErrorKind::BrokenPipe, true),
                (io::ErrorKind::StorageFull, false),
            ] {
                let mut sink = ForwardSink::new(cap, HOLD, Failing(kind), || false, || ());
                for _ in 0..200 {
                    sink.push(b"data");
                }
                assert_eq!(sink.finish().is_ok(), ok, "cap={cap} {kind:?}");
            }
        }
    }

    #[test]
    fn forward_sink_push_returns_on_stop_while_the_reader_is_stalled() {
        let (reader, writer) = io::pipe().unwrap();
        let mut sink = ForwardSink::new(0, HOLD, writer, || true, || ());
        for _ in 0..FORWARD_QUEUE_CHUNKS * 4 {
            sink.push(&[b'x'; 16 * 1024]);
        }
        drop(reader);
        // The closed reader and the stop notification can race.
        if let Err(err) = sink.finish() {
            assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        }
    }

    #[test]
    fn forward_finish_stops_waiting_and_discards_pending_writes() {
        struct Paused {
            entered: SyncSender<()>,
            resume: Receiver<()>,
            closed: SyncSender<usize>,
            writes: usize,
        }
        impl Write for Paused {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                if self.writes == 1 {
                    self.entered.send(()).unwrap();
                    self.resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    return Ok(1); // No suffix retry after cancellation.
                }
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Drop for Paused {
            fn drop(&mut self) {
                let _ = self.closed.send(self.writes);
            }
        }

        for cap in [0, 1024] {
            let (entered, ready) = sync_channel(1);
            let (release, resume) = sync_channel(1);
            let (closed, dropped) = sync_channel(1);
            let (sent, returned) = sync_channel(1);
            let cancel = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&cancel);
            let writer = Paused { entered, resume, closed, writes: 0 };
            let mut sink = ForwardSink::new(cap, HOLD, writer, move || stop.load(Ordering::Acquire), || ());
            sink.push(b"first");
            sink.push(b"second");
            let caller = thread::spawn(move || sent.send(sink.finish()).unwrap());

            let limit = Duration::from_secs(2);
            ready.recv_timeout(limit).unwrap();
            cancel.store(true, Ordering::Release);
            let outcome = returned.recv_timeout(limit);
            // Always release the synthetic writer, even if the wait regresses.
            let _ = release.send(());
            caller.join().unwrap();
            assert_eq!(outcome.unwrap().unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert_eq!(dropped.recv_timeout(limit).unwrap(), 1);
        }
    }

    #[test]
    fn chunk_boundaries_do_not_change_raw_or_decoded_prefixes() {
        let text = "aé日🦀z";
        let bytes = text.as_bytes();
        for cap in 0..=bytes.len() + 1 {
            for split in 0..=bytes.len() {
                let mut raw = CappedWriter::new(cap);
                let mut decoded = CappedWriter::new(cap);
                for chunk in [&bytes[..split], &[], &bytes[split..]] {
                    raw.push(chunk);
                    assert_eq!(decoded.write(chunk).unwrap(), chunk.len());
                }
                let end = cap.min(bytes.len());
                assert_eq!(raw.was_truncated(), cap < bytes.len());
                assert_eq!(raw.into_raw_bytes(), &bytes[..end]);
                let valid_end = (0..=end).rev().find(|&i| text.is_char_boundary(i)).unwrap();
                assert_eq!(decoded.into_vec(), &bytes[..valid_end]);
            }
        }
    }

    #[test]
    fn truncation_warning_preserves_stderr_and_identifies_lost_streams() {
        let mut stderr = "original".to_owned();
        TruncatedStreams::default().append_warning(&mut stderr);
        assert_eq!(stderr, "original");
        for (out, err, expected) in [
            (true, false, "stdout"),
            (false, true, "stderr"),
            (true, true, "stdout and stderr"),
        ] {
            let mut text = stderr.clone();
            TruncatedStreams {
                stdout: out,
                stderr: err,
            }
            .append_warning(&mut text);
            assert!(text.starts_with(&format!("original\n[fastsh: {expected} truncated")));
            assert_eq!(text.lines().count(), 2);
        }
    }

    #[test]
    fn incomplete_input_and_non_utf8_data_are_not_repaired() {
        for (cap, input, expected) in [
            (2, &[b'a', 0xe6][..], &[b'a', 0xe6][..]),
            (2, &[0xff, 0xe6, 0x97][..], &[0xff, 0xe6][..]),
        ] {
            let mut writer = CappedWriter::new(cap);
            writer.push(input);
            assert_eq!(writer.into_vec(), expected);
        }
    }
}
