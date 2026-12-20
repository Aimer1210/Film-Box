//! 子进程调用：带超时的同步等待，超时后强制结束进程
//!
//! 供 ffmpeg 参数探测、抽帧、硬件编码器探测这类「应当很快结束」的调用使用。
//! 长时间运行的任务（如拼接主进程）走各自带取消的运行循环，不在这里。

use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

/// 轮询子进程是否退出的间隔
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// 等待子进程退出；超时返回 `Ok(None)`，此时子进程仍然存活
fn wait_with_deadline(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() >= timeout {
            return Ok(None);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// 强制结束子进程并回收，避免留下孤儿进程
fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "子进程执行超时，已强制结束")
}

fn read_all<R: Read + ?Sized>(reader: &mut R) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    buf
}

/// 运行子进程并收集全部输出（stdin 关闭，stdout / stderr 接管道）。
///
/// 两个管道由独立线程持续读取，子进程输出再多也不会因为管道写满而卡住；
/// 超过 `timeout` 则结束进程并返回 [`io::ErrorKind::TimedOut`]。
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill(&mut child);
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "子进程的标准输出没有接入管道",
        ));
    };

    std::thread::scope(|scope| {
        let stdout_reader = scope.spawn(move || read_all(&mut stdout));
        let stderr_reader = scope.spawn(move || read_all(&mut stderr));

        let status = match wait_with_deadline(&mut child, timeout) {
            Ok(Some(status)) => Ok(status),
            Ok(None) => {
                kill(&mut child);
                Err(timed_out())
            }
            Err(e) => {
                kill(&mut child);
                Err(e)
            }
        };
        // 子进程退出（或已被结束）后管道写入端关闭，读取线程随即返回
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        status.map(|status| Output {
            status,
            stdout,
            stderr,
        })
    })
}

/// 运行子进程并等待退出，只关心退出状态（stdin / stdout / stderr 沿用调用方的设置）；
/// 超过 `timeout` 同样结束进程并返回 [`io::ErrorKind::TimedOut`]。
pub fn status_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<ExitStatus> {
    let mut child = cmd.spawn()?;
    match wait_with_deadline(&mut child, timeout) {
        Ok(Some(status)) => Ok(status),
        Ok(None) => {
            kill(&mut child);
            Err(timed_out())
        }
        Err(e) => {
            kill(&mut child);
            Err(e)
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn large_output_is_fully_captured() {
        // 输出 20 万字节，远超管道缓冲区：验证读取线程不会让子进程卡在写管道上
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::Out.Write('x' * 200000)",
        ]);
        let out = output_with_timeout(&mut cmd, Duration::from_secs(60)).expect("应正常结束");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 200_000);
    }

    #[test]
    fn hanging_process_is_killed_on_timeout() {
        let mut cmd = Command::new("ping");
        cmd.args(["-n", "30", "127.0.0.1"]);
        let start = Instant::now();
        let err = output_with_timeout(&mut cmd, Duration::from_millis(500))
            .err()
            .expect("应超时");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
