use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::{WebSocketStream, client_async};
use url::Url;

use crate::{Endpoint, MihomoError, Result};

/// WebSocket 推送流。连接断开或出现传输错误后结束（错误作为最后一项产出），由调用方负责重连。
pub type EventStream<T> = BoxStream<'static, Result<T>>;

pub(crate) trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

/// 按 `Endpoint` 建立底层流，再在其上完成 WebSocket 握手。`url` 是对应的 HTTP 地址。
pub(crate) async fn connect(
    endpoint: &Endpoint,
    mut url: Url,
    timeout: Duration,
) -> Result<WebSocketStream<Box<dyn Io>>> {
    let io = tokio::time::timeout(timeout, open_io(endpoint, &url))
        .await
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;

    // open_io 已拒绝 https；http 与 ws 同为 special scheme，set_scheme 不会失败
    let _ = url.set_scheme("ws");
    let mut request = url.as_str().into_client_request()?;
    if let Some(secret) = endpoint.secret() {
        let value = HeaderValue::from_str(&format!("Bearer {secret}"))
            .map_err(|_| MihomoError::Unsupported("secret contains invalid header characters"))?;
        request.headers_mut().insert(AUTHORIZATION, value);
    }

    let (ws, _) = tokio::time::timeout(timeout, client_async(request, io))
        .await
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    Ok(ws)
}

async fn open_io(endpoint: &Endpoint, url: &Url) -> Result<Box<dyn Io>> {
    match endpoint {
        #[cfg(unix)]
        Endpoint::Unix(path) => Ok(Box::new(tokio::net::UnixStream::connect(path).await?)),
        #[cfg(windows)]
        Endpoint::Pipe(name) => Ok(Box::new(open_pipe(name).await?)),
        Endpoint::Tcp { .. } => {
            if url.scheme() != "http" {
                return Err(MihomoError::Unsupported("websocket over TLS"));
            }
            let host = url.host_str().ok_or(MihomoError::Unsupported("controller url without host"))?;
            let port = url.port_or_known_default().unwrap_or(80);
            let stream = tokio::net::TcpStream::connect((host, port)).await?;
            stream.set_nodelay(true)?;
            Ok(Box::new(stream))
        }
    }
}

/// 管道的所有实例都在忙时（ERROR_PIPE_BUSY）重试，最多 1 秒
#[cfg(windows)]
async fn open_pipe(name: &str) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;
    use tokio::time::Instant;

    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match ClientOptions::new().open(name) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => {}
            Err(e) => return Err(e),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 把 WebSocket 文本帧逐条解析成 `T`。单条消息解析失败只产出一个错误，流继续；传输错误后流结束。
pub(crate) fn json_stream<T>(ws: WebSocketStream<Box<dyn Io>>) -> EventStream<T>
where
    T: DeserializeOwned + Send + 'static,
{
    futures::stream::unfold(Some(ws), |state| async move {
        let mut ws = state?;
        loop {
            let item = match ws.next().await? {
                Ok(Message::Text(text)) => serde_json::from_str(text.as_str()).map_err(MihomoError::from),
                Ok(Message::Binary(bin)) => serde_json::from_slice(&bin).map_err(MihomoError::from),
                Ok(Message::Close(_)) => return None,
                Ok(_) => continue,
                Err(e) => return Some((Err(e.into()), None)),
            };
            return Some((item, Some(ws)));
        }
    })
    .boxed()
}
