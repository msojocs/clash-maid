//! 单实例（docs/07-platform.md §6.2）。
//!
//! 数据目录上的文件锁决定谁是主实例；第二实例把命令行参数通过本地 socket（Windows 上是命名管道）
//! 转发给主实例，收到确认后退出。协议是一来一回两行 JSON：`{"v":1,"argv":[...]}` 和 `{"ok":true}`。

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout};

use crate::ipc;

const LOCK_FILE: &str = ".instance.lock";
#[cfg(unix)]
const SOCKET_FILE: &str = "instance.sock";
const PROTOCOL_VERSION: u32 = 1;
/// 第二实例连接主实例的总时长：主实例可能刚拿到锁，还没开始监听
const FORWARD_RETRY: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(100);
/// 一次请求从连接到回复的时限
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LINE: u64 = 64 * 1024;

pub struct SingleInstance {
    lock_path: PathBuf,
    #[cfg(unix)]
    socket: PathBuf,
    #[cfg(windows)]
    pipe: String,
    #[cfg(windows)]
    sddl: String,
}

/// 持有期间本进程是主实例。进程退出时锁由系统释放，不需要清理。
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

#[derive(Serialize, Deserialize)]
struct Request {
    v: u32,
    argv: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl SingleInstance {
    /// 锁放在数据目录，socket 放在运行期目录（与内核的 socket 相同的 0700 目录）
    pub fn new(data_dir: &Path, runtime_dir: &Path) -> io::Result<Self> {
        let lock_path = data_dir.join(LOCK_FILE);
        #[cfg(unix)]
        {
            let socket = ipc::socket_path(runtime_dir, data_dir, ipc::current_uid(), SOCKET_FILE);
            Ok(Self { lock_path, socket })
        }
        #[cfg(windows)]
        {
            let _ = runtime_dir;
            let sid = crate::identity::current_user_sid()?;
            Ok(Self { lock_path, pipe: ipc::pipe_name("instance", &sid, data_dir), sddl: ipc::owner_only_sddl(&sid) })
        }
    }

    /// 抢锁，锁被占用时返回 None。`wait` 不为零时在这段时间内重试（`--relaunch`：旧进程还在退出）。
    pub fn lock(&self, wait: Duration) -> io::Result<Option<InstanceLock>> {
        let file = File::options().read(true).write(true).create(true).truncate(false).open(&self.lock_path)?;
        let deadline = std::time::Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(InstanceLock { _file: file })),
                Err(TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(RETRY_INTERVAL);
                }
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// 主实例：开始接收第二实例转发的参数。需要在 tokio 运行时中调用；接收端被丢弃后停止监听。
    pub async fn listen(&self, _lock: &InstanceLock) -> io::Result<mpsc::UnboundedReceiver<Vec<String>>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.spawn_listener(tx).await?;
        Ok(rx)
    }

    /// 第二实例：把参数转发给主实例，主实例确认收到后返回
    pub async fn forward(&self, argv: &[String]) -> io::Result<()> {
        self.forward_within(argv, FORWARD_RETRY).await
    }

    async fn forward_within(&self, argv: &[String], retry: Duration) -> io::Result<()> {
        let deadline = Instant::now() + retry;
        let stream = loop {
            match self.connect().await {
                Ok(stream) => break stream,
                Err(e) if Instant::now() >= deadline => return Err(e),
                Err(_) => sleep(RETRY_INTERVAL).await,
            }
        };
        let request = Request { v: PROTOCOL_VERSION, argv: argv.to_vec() };
        let reply: Reply = timeout(IO_TIMEOUT, exchange(stream, &request)).await.map_err(|_| timed_out())??;
        if reply.ok { Ok(()) } else { Err(io::Error::other(reply.error.unwrap_or_else(|| "rejected".into()))) }
    }

    /// 持有锁时删除残留的 socket 是安全的：不会有别的主实例在用它
    #[cfg(unix)]
    async fn spawn_listener(&self, tx: mpsc::UnboundedSender<Vec<String>>) -> io::Result<()> {
        let dir = self.socket.parent().ok_or_else(|| io::Error::other("socket path has no parent"))?;
        ipc::prepare_socket_dir(dir)?;
        match std::fs::remove_file(&self.socket) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let listener = tokio::net::UnixListener::bind(&self.socket)?;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tx.closed() => break,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            tokio::spawn(serve(stream, tx.clone()));
                        }
                        Err(e) => {
                            // 多半是文件描述符耗尽，稍后再试
                            tracing::warn!("instance socket accept failed: {e}");
                            sleep(RETRY_INTERVAL).await;
                        }
                    },
                }
            }
        });
        Ok(())
    }

    /// 管道带有只允许当前用户访问的 DACL，并拒绝远程客户端。`first_pipe_instance` 保证管道不是别人抢先创建的。
    #[cfg(windows)]
    async fn spawn_listener(&self, tx: mpsc::UnboundedSender<Vec<String>>) -> io::Result<()> {
        let attrs = ipc::SecurityAttributes::from_sddl(&self.sddl)?;
        // 重启时旧进程的管道可能还没关闭
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut server = loop {
            match create_pipe(&self.pipe, &attrs, true) {
                Ok(server) => break server,
                Err(e) if Instant::now() >= deadline => return Err(e),
                Err(_) => sleep(RETRY_INTERVAL).await,
            }
        };
        let pipe = self.pipe.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tx.closed() => break,
                    connected = server.connect() => {
                        // 先建好下一个实例再处理这个连接，中间不会出现没有实例可连的空档
                        let next = match create_pipe(&pipe, &attrs, false) {
                            Ok(next) => next,
                            Err(e) => {
                                tracing::warn!("cannot create the instance pipe: {e}");
                                break;
                            }
                        };
                        let current = std::mem::replace(&mut server, next);
                        match connected {
                            Ok(()) => {
                                tokio::spawn(serve(current, tx.clone()));
                            }
                            Err(e) => tracing::debug!("instance pipe connect failed: {e}"),
                        }
                    }
                }
            }
        });
        Ok(())
    }

    #[cfg(unix)]
    async fn connect(&self) -> io::Result<tokio::net::UnixStream> {
        tokio::net::UnixStream::connect(&self.socket).await
    }

    /// 管道忙（ERROR_PIPE_BUSY）时由外层重试
    #[cfg(windows)]
    async fn connect(&self) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
        tokio::net::windows::named_pipe::ClientOptions::new().open(&self.pipe)
    }
}

#[cfg(windows)]
fn create_pipe(
    name: &str,
    attrs: &ipc::SecurityAttributes,
    first: bool,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    let mut options = tokio::net::windows::named_pipe::ServerOptions::new();
    options.first_pipe_instance(first).reject_remote_clients(true);
    // SAFETY: attrs 在调用期间有效，CreateNamedPipeW 不保留这个指针
    unsafe { options.create_with_security_attributes_raw(name, attrs.as_ptr()) }
}

/// 主实例处理一个连接
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(stream: S, tx: mpsc::UnboundedSender<Vec<String>>) {
    let result = timeout(IO_TIMEOUT, async {
        let mut stream = BufReader::new(stream);
        let reply = match read_line(&mut stream).await.and_then(|line| decode(&line)) {
            Ok(argv) => match tx.send(argv) {
                Ok(()) => Reply { ok: true, error: None },
                Err(_) => Reply { ok: false, error: Some("the instance is shutting down".into()) },
            },
            Err(e) => Reply { ok: false, error: Some(e.to_string()) },
        };
        write_line(&mut stream, &reply).await
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::debug!("instance request failed: {e}"),
        Err(_) => tracing::debug!("instance request timed out"),
    }
}

fn decode(line: &[u8]) -> io::Result<Vec<String>> {
    let request: Request = serde_json::from_slice(line)?;
    if request.v != PROTOCOL_VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unsupported protocol version {}", request.v)));
    }
    Ok(request.argv)
}

/// 第二实例：发送请求并读取回复
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(stream: S, request: &Request) -> io::Result<Reply> {
    let mut stream = BufReader::new(stream);
    write_line(&mut stream, request).await?;
    Ok(serde_json::from_slice(&read_line(&mut stream).await?)?)
}

async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    (&mut *reader).take(MAX_LINE).read_until(b'\n', &mut line).await?;
    if line.last() != Some(&b'\n') {
        let reason = if line.len() as u64 >= MAX_LINE { "message too long" } else { "connection closed early" };
        return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
    }
    Ok(line)
}

async fn write_line<W: AsyncWrite + Unpin, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let mut data = serde_json::to_vec(value)?;
    data.push(b'\n');
    writer.write_all(&data).await?;
    writer.flush().await
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the running instance did not reply")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn instance(tmp: &tempfile::TempDir) -> SingleInstance {
        SingleInstance::new(tmp.path(), &tmp.path().join("run")).unwrap()
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn lock_is_exclusive() {
        let tmp = tempfile::tempdir().unwrap();
        let a = instance(&tmp);
        let lock = a.lock(Duration::ZERO).unwrap().expect("first lock");
        assert!(a.lock(Duration::from_millis(250)).unwrap().is_none());
        drop(lock);
        assert!(a.lock(Duration::ZERO).unwrap().is_some());
    }

    #[tokio::test]
    async fn forwards_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = instance(&tmp);
        let lock = primary.lock(Duration::ZERO).unwrap().unwrap();
        // 上次异常退出留下的 socket 文件
        std::fs::create_dir_all(tmp.path().join("run")).unwrap();
        std::fs::write(&primary.socket, "").unwrap();
        let mut rx = primary.listen(&lock).await.unwrap();

        let secondary = instance(&tmp);
        secondary.forward(&args(&["--action", "toggle-tun"])).await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), args(&["--action", "toggle-tun"]));
        secondary.forward(&[]).await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), Vec::<String>::new());

        // 主实例不再接收后，转发失败
        drop(rx);
        let err = secondary.forward_within(&args(&["--show"]), Duration::from_millis(300)).await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn rejects_malformed_requests() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = instance(&tmp);
        let lock = primary.lock(Duration::ZERO).unwrap().unwrap();
        let mut rx = primary.listen(&lock).await.unwrap();

        for request in [&b"not json\n"[..], b"{\"v\":2,\"argv\":[]}\n"] {
            let mut stream = BufReader::new(tokio::net::UnixStream::connect(&primary.socket).await.unwrap());
            stream.write_all(request).await.unwrap();
            let reply: Reply = serde_json::from_slice(&read_line(&mut stream).await.unwrap()).unwrap();
            assert!(!reply.ok);
            assert!(reply.error.is_some());
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn gives_up_without_a_primary() {
        let tmp = tempfile::tempdir().unwrap();
        let started = Instant::now();
        assert!(instance(&tmp).forward_within(&[], Duration::from_millis(300)).await.is_err());
        assert!(started.elapsed() >= Duration::from_millis(300));
    }
}
