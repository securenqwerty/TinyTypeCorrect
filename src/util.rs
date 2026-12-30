//! Small process helpers shared by the command and LLM models.

use anyhow::{Context, Result};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub struct CmdOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run a command with an input on stdin and a hard timeout.
///
/// The child gets its own process group so a timeout also kills anything it
/// spawned; otherwise a hung grandchild could keep the output pipes open.
pub fn run_with_input(
    program: &str,
    args: &[String],
    input: &[u8],
    timeout: Duration,
) -> Result<CmdOutput> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setpgid is async-signal-safe and touches no shared state.
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("cannot run {program}"))?;
    #[cfg(unix)]
    let pid = child.id();

    if let Some(mut stdin) = child.stdin.take() {
        // Input is small; a child that exits early just closes the pipe.
        let _ = stdin.write_all(input);
    }
    let stdout = child.stdout.take().map(spawn_reader);
    let stderr = child.stderr.take().map(spawn_reader);

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            // SAFETY: negative pid addresses the child's process group.
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
            #[cfg(not(unix))]
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("{program} timed out after {} ms", timeout.as_millis());
        }
        thread::sleep(Duration::from_millis(5));
    };

    Ok(CmdOutput {
        success: status.success(),
        stdout: stdout.map(join_reader).unwrap_or_default(),
        stderr: stderr.map(join_reader).unwrap_or_default(),
    })
}

fn spawn_reader<R: Read + Send + 'static>(mut reader: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf);
        buf
    })
}

fn join_reader(handle: thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    handle.join().unwrap_or_default()
}

#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(not(unix))]
pub fn pid_alive(_pid: u32) -> bool {
    false
}

/// Split a command line into a program and arguments the way a shell would for
/// simple quoting (single and double quotes, backslash escapes).
pub fn split_command(line: &str) -> Option<(String, Vec<String>)> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut has = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                has = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    cur.push(c);
                }
            }
            '"' => {
                has = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => {
                            if let Some(next) = chars.next() {
                                cur.push(next);
                            }
                        }
                        _ => cur.push(c),
                    }
                }
            }
            '\\' => {
                has = true;
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if c.is_whitespace() => {
                if has {
                    parts.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                has = true;
                cur.push(c);
            }
        }
    }
    if has {
        parts.push(cur);
    }
    if parts.is_empty() {
        return None;
    }
    let program = parts.remove(0);
    Some((program, parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_simple_commands() {
        let (p, a) = split_command("hunspell -a -d en_US,ru_RU").unwrap();
        assert_eq!(p, "hunspell");
        assert_eq!(a, ["-a", "-d", "en_US,ru_RU"]);
        let (p, a) = split_command("sh -c 'echo hello world'").unwrap();
        assert_eq!(p, "sh");
        assert_eq!(a, ["-c", "echo hello world"]);
        assert!(split_command("   ").is_none());
    }

    #[test]
    fn runs_and_times_out() {
        let out = run_with_input(
            "sed",
            &["s/helo/hello/".to_string()],
            b"helo\n",
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(out.success);
        assert_eq!(out.stdout, b"hello\n");

        let err = run_with_input("sleep", &["10".to_string()], b"", Duration::from_millis(50));
        assert!(err.is_err());
    }
}
