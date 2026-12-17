use crate::error::{Result, ThumedError};
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_STDERR_LINES: usize = 20;
const MAX_STDERR_LINE_BYTES: usize = 4096;
const STDERR_DRAIN_WAIT: Duration = Duration::from_millis(100);

#[derive(Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub stdin: Option<Vec<u8>>,
    pub envs: Vec<(OsString, OsString)>,
}

/// Redact `stdin` in `Debug` output because commands such as `helm install -f -`
/// pass credentials over standard input.
impl fmt::Debug for CommandSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandSpec")
            .field("program", &self.program)
            .field("args", &self.args)
            .field(
                "stdin",
                &self
                    .stdin
                    .as_ref()
                    .map(|bytes| format!("<redacted {} bytes>", bytes.len())),
            )
            .field("envs", &self.envs)
            .finish()
    }
}

impl CommandSpec {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            stdin: None,
            envs: Vec::new(),
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_os_string()));
        self
    }

    pub fn stdin(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(data.into());
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.envs
            .push((key.as_ref().to_os_string(), value.as_ref().to_os_string()));
        self
    }

    pub fn display_command(&self) -> String {
        let program = self.program.to_string_lossy();
        if self.args.is_empty() {
            program.into_owned()
        } else {
            let args = self
                .args
                .iter()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            format!("{} {}", program, args)
        }
    }
}

pub fn map_spawn_error(tool: &str, error: io::Error) -> ThumedError {
    if error.kind() == io::ErrorKind::NotFound {
        ThumedError::MissingTool(tool.to_string())
    } else {
        ThumedError::Io(error)
    }
}

/// Active `kubectl port-forward` session.
///
/// For real child processes, `stdout` is discarded and `stderr` is continuously
/// drained on a background thread so OS pipe buffers cannot fill and deadlock.
#[derive(Debug)]
pub struct PortForward {
    inner: PortForwardInner,
}

#[derive(Debug)]
enum PortForwardInner {
    Process(ChildPortForward),
    #[cfg(test)]
    Fake(fake::FakePortForward),
}

impl PortForward {
    /// Returns true once this `kubectl port-forward` child has announced that
    /// it bound the requested local port.
    pub fn is_ready(&self) -> bool {
        match &self.inner {
            PortForwardInner::Process(process) => process.is_ready(),
            #[cfg(test)]
            PortForwardInner::Fake(fake) => fake.is_ready(),
        }
    }

    /// Returns the last stderr line if the port-forward process has exited.
    pub fn try_wait_exited(&mut self) -> Option<String> {
        match &mut self.inner {
            PortForwardInner::Process(process) => process.try_wait_exited(),
            #[cfg(test)]
            PortForwardInner::Fake(fake) => fake.try_wait_exited(),
        }
    }

    pub fn stop(&mut self) {
        match &mut self.inner {
            PortForwardInner::Process(process) => process.stop(),
            #[cfg(test)]
            PortForwardInner::Fake(fake) => fake.stop(),
        }
    }
}

impl Drop for PortForward {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Default, Debug)]
struct StderrBuffer {
    lines: VecDeque<String>,
    done: bool,
}

impl StderrBuffer {
    fn push_line(&mut self, raw: &[u8]) {
        let text = String::from_utf8_lossy(raw);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.lines.len() >= MAX_STDERR_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(trimmed.to_string());
    }
}

#[derive(Debug)]
struct ChildPortForward {
    child: Child,
    ready: Arc<AtomicBool>,
    stdout_state: Arc<(Mutex<bool>, Condvar)>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_state: Arc<(Mutex<StderrBuffer>, Condvar)>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl ChildPortForward {
    fn spawn(program: &OsStr, pod_name: &str, port: u16) -> Result<Self> {
        let ports = format!("{0}:{0}", port);
        let program_label = program.to_string_lossy().into_owned();
        let mut child = Command::new(program)
            .args(["port-forward", pod_name, &ports])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| map_spawn_error(&program_label, error))?;

        let ready = Arc::new(AtomicBool::new(false));
        let stdout_state = Arc::new((Mutex::new(false), Condvar::new()));
        let stdout_thread = if let Some(pipe) = child.stdout.take() {
            let ready_flag = Arc::clone(&ready);
            let done_state = Arc::clone(&stdout_state);
            match thread::Builder::new()
                .name("port-forward-stdout".to_string())
                .spawn(move || drain_forward_stdout(pipe, port, ready_flag, done_state))
            {
                Ok(handle) => Some(handle),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ThumedError::Io(error));
                }
            }
        } else {
            if let Ok(mut guard) = stdout_state.0.lock() {
                *guard = true;
            }
            None
        };

        let stderr_state = Arc::new((Mutex::new(StderrBuffer::default()), Condvar::new()));
        let stderr_thread = if let Some(pipe) = child.stderr.take() {
            let shared = Arc::clone(&stderr_state);
            match thread::Builder::new()
                .name("port-forward-stderr".to_string())
                .spawn(move || drain_stderr(pipe, shared))
            {
                Ok(handle) => Some(handle),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ThumedError::Io(error));
                }
            }
        } else {
            if let Ok(mut guard) = stderr_state.0.lock() {
                guard.done = true;
            }
            None
        };

        Ok(Self {
            child,
            ready,
            stdout_state,
            stdout_thread,
            stderr_state,
            stderr_thread,
        })
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Wait briefly for stdout/stderr drainers to observe EOF after the child
    /// has exited, without hanging indefinitely if a descendant inherited fds.
    fn finish_pipe_drains(&mut self) {
        let (stdout_lock, stdout_cvar) = &*self.stdout_state;
        let stdout_finished = if let Ok(guard) = stdout_lock.lock() {
            let (guard, _) = stdout_cvar
                .wait_timeout_while(guard, STDERR_DRAIN_WAIT, |done| !*done)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard
        } else {
            false
        };
        if stdout_finished {
            if let Some(handle) = self.stdout_thread.take() {
                let _ = handle.join();
            }
        } else {
            self.stdout_thread.take();
        }

        let (lock, cvar) = &*self.stderr_state;
        let finished = if let Ok(guard) = lock.lock() {
            let (guard, _) = cvar
                .wait_timeout_while(guard, STDERR_DRAIN_WAIT, |state| !state.done)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.done
        } else {
            false
        };
        if finished {
            if let Some(handle) = self.stderr_thread.take() {
                let _ = handle.join();
            }
        } else {
            // Detach rather than blocking the UI if a leaked descendant holds stderr open.
            self.stderr_thread.take();
        }
    }

    fn try_wait_exited(&mut self) -> Option<String> {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            return None;
        }
        self.finish_pipe_drains();
        let last = self
            .stderr_state
            .0
            .lock()
            .ok()
            .and_then(|state| state.lines.back().cloned())
            .unwrap_or_default();
        Some(last)
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.finish_pipe_drains();
    }
}

fn is_forward_ready_line(line: &str, port: u16) -> bool {
    let port_marker = format!(":{}", port);
    line.contains("Forwarding from") && line.contains(&port_marker)
}

/// Continuously drain `kubectl port-forward` stdout in bounded chunks and mark
/// the session ready only when this child announces its listener binding.
fn drain_forward_stdout<R: Read>(
    mut reader: R,
    port: u16,
    ready: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
) {
    let mut chunk = [0u8; 1024];
    let mut current = Vec::new();
    let mut truncated = false;

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                for &byte in &chunk[..n] {
                    if byte == b'\n' {
                        if !ready.load(Ordering::Relaxed)
                            && is_forward_ready_line(&String::from_utf8_lossy(&current), port)
                        {
                            ready.store(true, Ordering::Release);
                        }
                        current.clear();
                        truncated = false;
                    } else if !truncated {
                        if current.len() < MAX_STDERR_LINE_BYTES {
                            current.push(byte);
                        } else {
                            truncated = true;
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    if !current.is_empty()
        && !ready.load(Ordering::Relaxed)
        && is_forward_ready_line(&String::from_utf8_lossy(&current), port)
    {
        ready.store(true, Ordering::Release);
    }
    if let Ok(mut guard) = done.0.lock() {
        *guard = true;
        done.1.notify_all();
    }
}

/// Drain stderr in bounded byte chunks, handling invalid UTF-8 and unbounded
/// lines without failing or growing memory arbitrarily.
fn drain_stderr<R: Read>(mut reader: R, state: Arc<(Mutex<StderrBuffer>, Condvar)>) {
    let mut chunk = [0u8; 1024];
    let mut current = Vec::new();
    let mut truncated = false;

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                for &byte in &chunk[..n] {
                    if byte == b'\n' {
                        if let Ok(mut guard) = state.0.lock() {
                            guard.push_line(&current);
                        }
                        current.clear();
                        truncated = false;
                    } else if !truncated {
                        if current.len() < MAX_STDERR_LINE_BYTES {
                            current.push(byte);
                        } else {
                            truncated = true;
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    if let Ok(mut guard) = state.0.lock() {
        if !current.is_empty() {
            guard.push_line(&current);
        }
        guard.done = true;
        state.1.notify_all();
    }
}

pub trait CommandRunner {
    fn run_command(&self, spec: &CommandSpec) -> Result<String>;
    fn run_interactive(&self, program: &OsStr, args: &[OsString]) -> Result<()>;
    fn spawn_port_forward(&self, program: &OsStr, pod_name: &str, port: u16)
        -> Result<PortForward>;
    fn open_url(&self, url: &str) -> Result<()>;
}

/// Production process runner backed by `std::process::Command`.
#[derive(Default, Debug)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run_command(&self, spec: &CommandSpec) -> Result<String> {
        let program_label = spec.program.to_string_lossy().into_owned();
        let mut command = Command::new(&spec.program);
        command.args(&spec.args);
        for (key, value) in &spec.envs {
            command.env(key, value);
        }

        let (output, stdin_error) = if let Some(stdin_bytes) = &spec.stdin {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|error| map_spawn_error(&program_label, error))?;
            let stdin = child.stdin.take();

            // Write stdin concurrently while wait_with_output drains stdout and
            // stderr so large outputs cannot deadlock on OS pipe buffers.
            let (write_result, output_result) = thread::scope(|scope| {
                let writer = match stdin {
                    Some(mut pipe) => match thread::Builder::new()
                        .name("cmd-stdin".to_string())
                        .spawn_scoped(scope, move || {
                            let result = pipe.write_all(stdin_bytes);
                            drop(pipe);
                            result
                        }) {
                        Ok(handle) => Some(handle),
                        Err(spawn_err) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return (Err(spawn_err), Err(io::Error::other("stdin spawn failed")));
                        }
                    },
                    None => None,
                };
                let output_result = child.wait_with_output();
                let write_result = match writer {
                    Some(handle) => handle
                        .join()
                        .unwrap_or_else(|_| Err(io::Error::other("stdin writer thread panicked"))),
                    None => Ok(()),
                };
                (write_result, output_result)
            });

            match write_result {
                Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
                    return Err(error.into());
                }
                Err(broken_pipe) => (output_result?, Some(broken_pipe)),
                Ok(()) => (output_result?, None),
            }
        } else {
            (
                command
                    .output()
                    .map_err(|error| map_spawn_error(&program_label, error))?,
                None,
            )
        };

        if !output.status.success() {
            return Err(ThumedError::CommandFailed {
                cmd: spec.display_command(),
                stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            });
        }
        // Only ignore BrokenPipe when the child exited non-zero and surfaced
        // stderr; a zero exit after truncated stdin delivery is still an I/O error.
        if let Some(write_err) = stdin_error {
            return Err(write_err.into());
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn run_interactive(&self, program: &OsStr, args: &[OsString]) -> Result<()> {
        let program_label = program.to_string_lossy().into_owned();
        let status = Command::new(program)
            .args(args)
            .status()
            .map_err(|error| map_spawn_error(&program_label, error))?;
        if !status.success() {
            return Err(ThumedError::CommandFailed {
                cmd: format!(
                    "{} {}",
                    program_label,
                    args.iter()
                        .map(|arg| arg.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(" ")
                )
                .trim()
                .to_string(),
                stderr: status.to_string(),
            });
        }
        Ok(())
    }

    fn spawn_port_forward(
        &self,
        program: &OsStr,
        pod_name: &str,
        port: u16,
    ) -> Result<PortForward> {
        Ok(PortForward {
            inner: PortForwardInner::Process(ChildPortForward::spawn(program, pod_name, port)?),
        })
    }

    fn open_url(&self, url: &str) -> Result<()> {
        if url.chars().any(|c| "&|<>^%\"'\r\n".contains(c)) {
            return Err(ThumedError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid browser URL",
            )));
        }
        let mut cmd = if cfg!(target_os = "macos") {
            let mut c = Command::new("open");
            c.arg(url);
            c
        } else if cfg!(windows) {
            let mut c = Command::new("rundll32.exe");
            c.args(["url.dll,FileProtocolHandler", url]);
            c
        } else {
            let mut c = Command::new("xdg-open");
            c.arg(url);
            c
        };
        let program = cmd.get_program().to_string_lossy().into_owned();
        // Prepare the off-thread reaper before spawning the launcher so thread
        // creation failure can never leave an unwaited child behind.
        let (tx, rx) = mpsc::channel::<Child>();
        let reaper_ready = thread::Builder::new()
            .name("open-url-reaper".to_string())
            .spawn(move || {
                if let Ok(mut child) = rx.recv() {
                    let _ = child.wait();
                }
            })
            .is_ok();
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| map_spawn_error(&program, error))?;
        if reaper_ready {
            if let Err(mpsc::SendError(mut child)) = tx.send(child) {
                let _ = child.wait();
            }
        } else {
            let _ = child.wait();
        }
        Ok(())
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default, Debug)]
    struct FakeForwardState {
        ready: bool,
        exited: Option<String>,
        stopped: bool,
    }

    #[derive(Clone, Debug)]
    pub struct FakeForwardHandle {
        state: Arc<Mutex<FakeForwardState>>,
    }

    impl FakeForwardHandle {
        pub fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeForwardState::default())),
            }
        }

        pub fn set_ready(&self) {
            self.state.lock().unwrap().ready = true;
        }

        pub fn fail_with(&self, stderr: impl Into<String>) {
            self.state.lock().unwrap().exited = Some(stderr.into());
        }

        pub fn was_stopped(&self) -> bool {
            self.state.lock().unwrap().stopped
        }
    }

    #[derive(Debug)]
    pub(super) struct FakePortForward {
        state: Arc<Mutex<FakeForwardState>>,
    }

    impl FakePortForward {
        pub(super) fn is_ready(&self) -> bool {
            self.state.lock().unwrap().ready
        }

        pub(super) fn try_wait_exited(&mut self) -> Option<String> {
            self.state.lock().unwrap().exited.clone()
        }

        pub(super) fn stop(&mut self) {
            self.state.lock().unwrap().stopped = true;
        }
    }

    #[derive(Clone, Debug)]
    pub struct SpawnedForward {
        pub program: String,
        pub pod_name: String,
        pub port: u16,
        pub handle: FakeForwardHandle,
    }

    type CommandHandler = Box<dyn Fn(&CommandSpec) -> Result<String>>;

    pub struct FakeRunner {
        handler: CommandHandler,
        pub commands: RefCell<Vec<CommandSpec>>,
        pub interactive_calls: RefCell<Vec<Vec<String>>>,
        pub opened_urls: RefCell<Vec<String>>,
        pub spawned_forwards: RefCell<Vec<SpawnedForward>>,
        interactive_error: RefCell<Option<String>>,
        open_url_error: RefCell<Option<String>>,
    }

    impl FakeRunner {
        pub fn new(handler: impl Fn(&CommandSpec) -> Result<String> + 'static) -> Self {
            Self {
                handler: Box::new(handler),
                commands: RefCell::new(Vec::new()),
                interactive_calls: RefCell::new(Vec::new()),
                opened_urls: RefCell::new(Vec::new()),
                spawned_forwards: RefCell::new(Vec::new()),
                interactive_error: RefCell::new(None),
                open_url_error: RefCell::new(None),
            }
        }

        pub fn failing_all(stderr: &'static str) -> Self {
            Self::new(move |spec| {
                Err(ThumedError::CommandFailed {
                    cmd: spec.display_command(),
                    stderr: stderr.to_string(),
                })
            })
        }

        pub fn set_interactive_error(&self, stderr: impl Into<String>) {
            *self.interactive_error.borrow_mut() = Some(stderr.into());
        }

        pub fn set_open_url_error(&self, stderr: impl Into<String>) {
            *self.open_url_error.borrow_mut() = Some(stderr.into());
        }

        pub fn latest_forward(&self) -> Option<FakeForwardHandle> {
            self.spawned_forwards
                .borrow()
                .last()
                .map(|entry| entry.handle.clone())
        }
    }

    impl CommandRunner for FakeRunner {
        fn run_command(&self, spec: &CommandSpec) -> Result<String> {
            self.commands.borrow_mut().push(spec.clone());
            (self.handler)(spec)
        }

        fn run_interactive(&self, program: &OsStr, args: &[OsString]) -> Result<()> {
            let mut call = vec![program.to_string_lossy().into_owned()];
            call.extend(args.iter().map(|arg| arg.to_string_lossy().into_owned()));
            self.interactive_calls.borrow_mut().push(call);
            if let Some(stderr) = self.interactive_error.borrow().clone() {
                return Err(ThumedError::CommandFailed {
                    cmd: "kubectl exec".to_string(),
                    stderr,
                });
            }
            Ok(())
        }

        fn spawn_port_forward(
            &self,
            program: &OsStr,
            pod_name: &str,
            port: u16,
        ) -> Result<PortForward> {
            let handle = FakeForwardHandle::new();
            let state = Arc::clone(&handle.state);
            self.spawned_forwards.borrow_mut().push(SpawnedForward {
                program: program.to_string_lossy().into_owned(),
                pod_name: pod_name.to_string(),
                port,
                handle,
            });
            Ok(PortForward {
                inner: PortForwardInner::Fake(FakePortForward { state }),
            })
        }

        fn open_url(&self, url: &str) -> Result<()> {
            self.opened_urls.borrow_mut().push(url.to_string());
            if let Some(stderr) = self.open_url_error.borrow().clone() {
                return Err(ThumedError::CommandFailed {
                    cmd: "open".to_string(),
                    stderr,
                });
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_executable_maps_to_missing_tool() {
        let error = SystemRunner
            .run_command(&CommandSpec::new("thumed_helper_definitely_missing_binary"))
            .unwrap_err();
        assert!(matches!(error, ThumedError::MissingTool(_)));
    }

    #[test]
    fn display_command_formats_program_and_args() {
        assert_eq!(CommandSpec::new("helm").display_command(), "helm");
        assert_eq!(
            CommandSpec::new("kubectl")
                .args(["get", "pods"])
                .display_command(),
            "kubectl get pods"
        );
    }

    #[test]
    fn debug_redacts_command_stdin() {
        let spec = CommandSpec::new("helm")
            .args(["install", "pod01", "-f", "-"])
            .stdin(b"password: SuperSecretPassword".to_vec());
        let rendered = format!("{:?}", spec);
        assert!(!rendered.contains("SuperSecretPassword"));
        assert!(rendered.contains("redacted"));
    }

    #[test]
    fn drain_stderr_handles_invalid_utf8_and_bounds_line_count() {
        let state = Arc::new((Mutex::new(StderrBuffer::default()), Condvar::new()));
        let mut input = Vec::new();
        for i in 0..30 {
            input.extend_from_slice(format!("line {}\n", i).as_bytes());
        }
        input.extend_from_slice(b"bad \xff utf8\n");
        drain_stderr(&input[..], Arc::clone(&state));

        let guard = state.0.lock().unwrap();
        assert!(guard.done);
        assert_eq!(guard.lines.len(), MAX_STDERR_LINES);
        assert_eq!(
            guard.lines.back().map(String::as_str),
            Some("bad \u{fffd} utf8")
        );
    }

    #[test]
    fn drain_forward_stdout_marks_ready_only_on_matching_port_banner() {
        let ready = Arc::new(AtomicBool::new(false));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let wrong_port = b"Forwarding from 127.0.0.1:9999 -> 8787\n";
        drain_forward_stdout(&wrong_port[..], 8787, Arc::clone(&ready), Arc::clone(&done));
        assert!(!ready.load(Ordering::Acquire));

        let matching = b"Forwarding from 127.0.0.1:8787 -> 8787\n";
        let done2 = Arc::new((Mutex::new(false), Condvar::new()));
        drain_forward_stdout(&matching[..], 8787, Arc::clone(&ready), Arc::clone(&done2));
        assert!(ready.load(Ordering::Acquire));
    }
}
