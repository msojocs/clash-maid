//! 帧与编码（docs/03-service.md §6.1）：4 字节大端长度前缀 + CBOR

use std::io;

use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, LengthDelimitedCodec};

use crate::proto::ErrorCode;

/// 单帧上限；bundle 最大 64 MiB，留出编码开销
pub const MAX_FRAME: usize = 80 << 20;

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("cannot encode the message: {0}")]
    Encode(String),
    #[error("malformed message: {0}")]
    Decode(String),
    #[error("connection closed")]
    Closed,
    #[error("the service speaks protocol {protocol} (version {service_version})")]
    ProtocolMismatch { protocol: u32, service_version: String },
    #[error("{code:?}: {message}")]
    Service { code: ErrorCode, message: String },
    #[error("unexpected reply: {0}")]
    Unexpected(String),
}

impl IpcError {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Service { code, .. } => Some(*code),
            Self::ProtocolMismatch { .. } => Some(ErrorCode::ProtocolMismatch),
            _ => None,
        }
    }
}

/// 编码一条消息，不含长度前缀
pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, IpcError> {
    let mut buf = Vec::new();
    ciborium::into_writer(message, &mut buf).map_err(|e| IpcError::Encode(e.to_string()))?;
    if buf.len() > MAX_FRAME {
        return Err(IpcError::Encode(format!("{} bytes exceeds the frame limit", buf.len())));
    }
    Ok(buf)
}

/// 解码一帧。服务收到的消息都经过这里，fuzz/ 中的模糊测试也从这里进入
pub fn decode<T: DeserializeOwned>(frame: &[u8]) -> Result<T, IpcError> {
    ciborium::from_reader(frame).map_err(|e| IpcError::Decode(e.to_string()))
}

/// 一条连接，两端都用它收发消息
pub struct Connection<S> {
    framed: Framed<S, LengthDelimitedCodec>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    pub fn new(stream: S) -> Self {
        let codec = LengthDelimitedCodec::builder().max_frame_length(MAX_FRAME).new_codec();
        Self { framed: Framed::new(stream, codec) }
    }

    pub async fn send<T: Serialize>(&mut self, message: &T) -> Result<(), IpcError> {
        self.framed.send(Bytes::from(encode(message)?)).await?;
        Ok(())
    }

    pub async fn recv<T: DeserializeOwned>(&mut self) -> Result<T, IpcError> {
        match self.framed.next().await {
            None => Err(IpcError::Closed),
            // 帧超长也在这里：codec 把它报告成 InvalidData
            Some(Err(e)) if e.kind() == io::ErrorKind::InvalidData => Err(IpcError::Decode(e.to_string())),
            Some(Err(e)) => Err(e.into()),
            Some(Ok(frame)) => decode(&frame),
        }
    }

    /// 改变接收的单帧上限，默认为 [`MAX_FRAME`]
    pub fn set_max_frame(&mut self, max: usize) {
        self.framed.codec_mut().set_max_frame_length(max.min(MAX_FRAME));
    }

    pub fn get_ref(&self) -> &S {
        self.framed.get_ref()
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::proto::*;

    #[tokio::test]
    async fn round_trips_messages() {
        let (a, b) = tokio::io::duplex(1 << 20);
        let (mut a, mut b) = (Connection::new(a), Connection::new(b));
        let bundle = RuntimeBundle {
            config_yaml: b"mixed-port: 7890\n".to_vec(),
            files: vec![BundleFile { path: "providers/a.yaml".into(), content: vec![0, 1, 255], seed: true }],
        };
        let request = Request::StartCore { channel: CoreChannel::Alpha, bundle: bundle.clone(), force: false };
        a.send(&request).await.unwrap();
        assert_eq!(b.recv::<Request>().await.unwrap(), request);

        let check = Request::CheckConfig { channel: CoreChannel::Stable, bundle };
        a.send(&check).await.unwrap();
        assert_eq!(b.recv::<Request>().await.unwrap(), check);

        let reply = Response::Started {
            pid: 7,
            controller: ControllerAddr::Unix("/run/x.sock".into()),
            core_version: "v1".into(),
        };
        b.send(&reply).await.unwrap();
        assert_eq!(a.recv::<Response>().await.unwrap(), reply);
        let event = Event::CoreExited { code: Some(1), last_lines: vec!["fatal".into()], restarting: true };
        b.send(&event).await.unwrap();
        assert_eq!(a.recv::<Event>().await.unwrap(), event);

        drop(b);
        assert!(matches!(a.recv::<Response>().await, Err(IpcError::Closed)));
    }

    #[tokio::test]
    async fn encodes_bytes_compactly() {
        let mut buf = Vec::new();
        let file = BundleFile { path: "a".into(), content: vec![0xab; 1000], seed: false };
        ciborium::into_writer(&file, &mut buf).unwrap();
        // 字节串而不是每个字节一个整数
        assert!(buf.len() < 1100, "{}", buf.len());
    }

    #[tokio::test]
    async fn rejects_bad_frames() {
        let (a, mut raw) = tokio::io::duplex(1 << 16);
        let mut a = Connection::new(a);
        raw.write_all(&[0, 0, 0, 3, 0xff, 0xff, 0xff]).await.unwrap();
        assert!(matches!(a.recv::<Request>().await, Err(IpcError::Decode(_))));
        // 声明的长度超过上限时不等数据就报错
        raw.write_all(&(MAX_FRAME as u32 + 1).to_be_bytes()).await.unwrap();
        assert!(matches!(a.recv::<Request>().await, Err(IpcError::Decode(_))));

        let (a, mut raw) = tokio::io::duplex(1 << 16);
        let mut a = Connection::new(a);
        a.set_max_frame(16);
        raw.write_all(&17u32.to_be_bytes()).await.unwrap();
        assert!(matches!(a.recv::<Request>().await, Err(IpcError::Decode(_))));
    }

    #[tokio::test]
    async fn limits_nesting() {
        let (a, mut raw) = tokio::io::duplex(1 << 16);
        let mut a = Connection::new(a);
        // 深度嵌套的数组不会把栈耗尽
        let body = vec![0x81u8; 10_000];
        raw.write_all(&(body.len() as u32).to_be_bytes()).await.unwrap();
        raw.write_all(&body).await.unwrap();
        assert!(matches!(a.recv::<Request>().await, Err(IpcError::Decode(_))));
    }
}
