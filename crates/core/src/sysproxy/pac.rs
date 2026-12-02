//! PAC 服务（docs/07-platform.md §2.4）：只监听 127.0.0.1，只响应 `GET` / `HEAD /pac`。
//!
//! 每个连接只处理一个请求，回复后关闭。请求头限制在 8 KiB，整个请求 5 秒内完成。

use std::io;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// PAC 内容中的端口占位符，写法与 CVR 相同
pub const PORT_PLACEHOLDER: &str = "%mixed-port%";
const MAX_HEAD: usize = 8 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub struct PacServer {
    port: u16,
    script: Arc<ArcSwapOption<String>>,
    task: JoinHandle<()>,
}

impl PacServer {
    /// 优先使用 `preferred` 端口，被占用时换一个系统分配的端口
    pub async fn bind(preferred: Option<u16>) -> io::Result<Self> {
        let listener = match preferred {
            Some(port) => match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
                Ok(listener) => listener,
                Err(e) => {
                    tracing::info!(port, "the PAC port is not available, picking another one: {e}");
                    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?
                }
            },
            None => TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?,
        };
        let port = listener.local_addr()?.port();
        let script = Arc::new(ArcSwapOption::empty());
        let task = tokio::spawn(accept(listener, port, script.clone()));
        Ok(Self { port, script, task })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// 替换脚本，返回写入系统的 URL：带上内容哈希，内容变化时 URL 随之变化，迫使 WinINet 丢弃缓存
    pub fn set_script(&self, content: &str, proxy_port: u16) -> String {
        let script = content.replace(PORT_PLACEHOLDER, &proxy_port.to_string());
        let hash = hex::encode(&Sha256::digest(script.as_bytes())[..4]);
        self.script.store(Some(Arc::new(script)));
        format!("http://127.0.0.1:{}/pac?t={hash}", self.port)
    }

    /// 关闭监听并等它结束，之后可以立即重新绑定同一个端口
    pub async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for PacServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn accept(listener: TcpListener, port: u16, script: Arc<ArcSwapOption<String>>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(serve(stream, port, script.clone()));
            }
            Err(e) => {
                tracing::warn!("PAC server accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn serve(mut stream: TcpStream, port: u16, script: Arc<ArcSwapOption<String>>) {
    let result = timeout(IO_TIMEOUT, async {
        let head = read_head(&mut stream).await?;
        let response = respond(&head, port, script.load().as_deref().map(String::as_str));
        stream.write_all(&response).await?;
        stream.shutdown().await
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::debug!("PAC request failed: {e}"),
        Err(_) => tracing::debug!("PAC request timed out"),
    }
}

/// 读到空行为止；超过上限时返回已读到的部分，由 [`respond`] 拒绝
async fn read_head(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.ends_with(b"\r\n\r\n") && head.len() <= MAX_HEAD {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed early"));
        }
        head.extend_from_slice(&buf[..n]);
    }
    Ok(head)
}

/// `script` 为 None 表示还不知道代理端口（内核没有就绪）
fn respond(head: &[u8], port: u16, script: Option<&str>) -> Vec<u8> {
    let Some(text) = std::str::from_utf8(head).ok().filter(|t| t.len() <= MAX_HEAD && t.ends_with("\r\n\r\n")) else {
        return status(400, "Bad Request");
    };
    let mut lines = text.split("\r\n");
    let request = lines.next().unwrap_or_default();
    let (method, target) = match request.split(' ').collect::<Vec<_>>()[..] {
        [method, target, version] if version.starts_with("HTTP/1.") => (method, target),
        _ => return status(400, "Bad Request"),
    };
    // 只接受唯一的 Host 头，并且必须是本机地址：防止 DNS 重绑定
    let hosts: Vec<&str> = lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim())
        .collect();
    let allowed = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if !matches!(hosts[..], [host] if allowed.iter().any(|a| a.eq_ignore_ascii_case(host))) {
        return status(403, "Forbidden");
    }
    if target.split(['?', '#']).next() != Some("/pac") {
        return status(404, "Not Found");
    }
    if method != "GET" && method != "HEAD" {
        return status(405, "Method Not Allowed");
    }
    let Some(script) = script else {
        return status(503, "Service Unavailable");
    };
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-ns-proxy-autoconfig\r\nCache-Control: no-store\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        script.len()
    )
    .into_bytes();
    if method == "GET" {
        response.extend_from_slice(script.as_bytes());
    }
    response
}

fn status(code: u16, reason: &str) -> Vec<u8> {
    let allow = if code == 405 { "Allow: GET, HEAD\r\n" } else { "" };
    format!("HTTP/1.1 {code} {reason}\r\n{allow}Content-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(head: &str) -> String {
        String::from_utf8(respond(head.as_bytes(), 33331, Some("function FindProxyForURL() {}"))).unwrap()
    }

    #[test]
    fn requests() {
        let ok = request("GET /pac?t=1 HTTP/1.1\r\nHost: 127.0.0.1:33331\r\n\r\n");
        assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "{ok}");
        assert!(ok.contains("\r\nContent-Type: application/x-ns-proxy-autoconfig\r\n"), "{ok}");
        assert!(ok.contains("\r\nCache-Control: no-store\r\n"), "{ok}");
        assert!(ok.ends_with("\r\n\r\nfunction FindProxyForURL() {}"), "{ok}");

        let head = request("HEAD /pac HTTP/1.0\r\nhost: LOCALHOST:33331\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n") && head.ends_with("\r\n\r\n"), "{head}");
        assert!(head.contains("Content-Length: 29\r\n"), "{head}");

        let code = |head: &str| request(head)[9..12].to_string();
        assert_eq!(code("GET /pac HTTP/1.1\r\nHost: evil.example:33331\r\n\r\n"), "403");
        assert_eq!(code("GET /pac HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"), "403");
        assert_eq!(code("GET /pac HTTP/1.1\r\n\r\n"), "403");
        assert_eq!(code("GET /pac HTTP/1.1\r\nHost: 127.0.0.1:33331\r\nHost: evil\r\n\r\n"), "403");
        assert_eq!(code("GET /other HTTP/1.1\r\nHost: 127.0.0.1:33331\r\n\r\n"), "404");
        assert_eq!(code("POST /pac HTTP/1.1\r\nHost: 127.0.0.1:33331\r\n\r\n"), "405");
        assert_eq!(code("GET /pac\r\n\r\n"), "400");
        assert_eq!(code("GET /pac HTTP/1.1\r\nHost: 127.0.0.1:33331\r\n"), "400");
        let waiting = String::from_utf8(respond(b"GET /pac HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n", 1, None)).unwrap();
        assert!(waiting.starts_with("HTTP/1.1 503 "), "{waiting}");
    }

    #[tokio::test]
    async fn serves_the_script() {
        let server = PacServer::bind(None).await.unwrap();
        let port = server.port();
        let url = server.set_script("PROXY 127.0.0.1:%mixed-port%", 7897);
        assert!(url.starts_with(&format!("http://127.0.0.1:{port}/pac?t=")), "{url}");
        assert_eq!(url.len(), format!("http://127.0.0.1:{port}/pac?t=").len() + 8);
        assert_ne!(server.set_script("PROXY 127.0.0.1:%mixed-port%", 7890), url);

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(format!("GET /pac HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.ends_with("\r\n\r\nPROXY 127.0.0.1:7890"), "{response}");

        // 端口被占用时换一个
        let other = PacServer::bind(Some(port)).await.unwrap();
        assert_ne!(other.port(), port);
        server.stop().await;
        assert_eq!(PacServer::bind(Some(port)).await.unwrap().port(), port);
    }
}
