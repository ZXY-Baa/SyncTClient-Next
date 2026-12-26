//! BEP 的线格式：Hello 的私有框、普通消息的帧、LZ4 压缩。
//!
//! 规范里的形状：
//! ```text
//! Hello:  u32 魔数 0x2EA7D90B | u16 长度 | Hello(protobuf)
//! 普通帧: u16 头长度 | Header(protobuf) | u32 消息长度 | 消息
//! LZ4:    压缩后的消息 = u32 原始长度 | 一个 LZ4 block
//! ```

use std::io::{self, Read, Write};

use prost::Message;

use crate::messages::{Header, Hello, MessageCompression, MessageType};

/// Hello 前面的 4 字节魔数。
pub const HELLO_MAGIC: u32 = 0x2EA7_D90B;

/// 一条消息（解压之后）的最大长度，跟 Syncthing 的 MaxMessageLen 一样。
pub const MAX_MESSAGE_LENGTH: usize = 500 * 1000 * 1000;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// 写一条 Hello：`u32 魔数 | u16 长度 | protobuf`。
pub fn write_hello<W: Write>(writer: &mut W, hello: &Hello) -> io::Result<()> {
    let payload = hello.encode_to_vec();
    let len = u16::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Hello 太长"))?;

    let mut frame = Vec::with_capacity(6 + payload.len());
    frame.extend_from_slice(&HELLO_MAGIC.to_be_bytes());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    writer.write_all(&frame)?;
    writer.flush()
}

/// 读一条 Hello。
pub fn read_hello<R: Read>(reader: &mut R) -> io::Result<Hello> {
    let mut head = [0u8; 6];
    reader.read_exact(&mut head)?;
    let magic = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    if magic != HELLO_MAGIC {
        return Err(invalid(format!(
            "不是 Syncthing 的 Hello（魔数 0x{magic:08X}）"
        )));
    }

    let len = usize::from(u16::from_be_bytes([head[4], head[5]]));
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;

    Hello::decode(payload.as_slice())
        .map_err(|e| invalid(format!("Hello 解不开：{e}")))
}

/// 一条读到的消息（已经解压）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub message_type: MessageType,
    pub payload: Vec<u8>,
}

/// 写一条普通消息：`u16 头长度 | 头 | u32 消息长度 | 消息`。
///
/// 写的时候不压缩。BEP 允许任何一方自己决定压不压。
pub fn write_frame<W: Write>(
    writer: &mut W,
    message_type: MessageType,
    payload: &[u8],
) -> io::Result<()> {
    let header = Header {
        r#type: message_type as i32,
        compression: MessageCompression::None as i32,
    };
    write_frame_with_header(writer, &header, payload)
}

fn write_frame_with_header<W: Write>(
    writer: &mut W,
    header: &Header,
    payload: &[u8],
) -> io::Result<()> {
    let header_bytes = header.encode_to_vec();
    let header_len = u16::try_from(header_bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "头部太长"))?;
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "消息太长"))?;

    let mut out = Vec::with_capacity(2 + header_bytes.len() + 4 + payload.len());
    out.extend_from_slice(&header_len.to_be_bytes());
    out.extend_from_slice(&header_bytes);
    out.extend_from_slice(&payload_len.to_be_bytes());
    out.extend_from_slice(payload);
    writer.write_all(&out)?;
    writer.flush()
}

/// 读一条普通消息，需要的话解压。
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Frame> {
    let mut two = [0u8; 2];
    reader.read_exact(&mut two)?;
    let header_len = usize::from(u16::from_be_bytes(two));

    let mut header_bytes = vec![0u8; header_len];
    reader.read_exact(&mut header_bytes)?;
    let header = Header::decode(header_bytes.as_slice())
        .map_err(|e| invalid(format!("帧头解不开：{e}")))?;

    let message_type = MessageType::try_from(header.r#type)
        .map_err(|_| invalid(format!("未知的消息类型 {}", header.r#type)))?;

    let mut four = [0u8; 4];
    reader.read_exact(&mut four)?;
    let payload_len = u32::from_be_bytes(four) as usize;
    if payload_len > MAX_MESSAGE_LENGTH {
        return Err(invalid(format!("消息长度 {payload_len} 超过上限")));
    }

    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload)?;

    let compression = MessageCompression::try_from(header.compression)
        .map_err(|_| invalid(format!("未知的压缩方式 {}", header.compression)))?;

    let payload = match compression {
        MessageCompression::None => payload,
        MessageCompression::Lz4 => decompress_lz4(&payload)?,
    };

    Ok(Frame {
        message_type,
        payload,
    })
}

/// 解开一个 LZ4 压缩的消息：`u32 原始长度 | LZ4 block`。
fn decompress_lz4(compressed: &[u8]) -> io::Result<Vec<u8>> {
    if compressed.len() < 4 {
        return Err(invalid(format!(
            "压缩后的消息只有 {} 字节，至少要有 4 字节长度",
            compressed.len()
        )));
    }

    let size = u32::from_be_bytes([compressed[0], compressed[1], compressed[2], compressed[3]]) as usize;
    if size > MAX_MESSAGE_LENGTH {
        return Err(invalid(format!("解压后的长度 {size} 超过上限")));
    }

    lz4_flex::block::decompress(&compressed[4..], size)
        .map_err(|e| invalid(format!("LZ4 解不开：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_round_trip() {
        let hello = Hello {
            device_name: "测试机".to_owned(),
            client_name: "synctclient-next".to_owned(),
            client_version: "v0.1.0".to_owned(),
            num_connections: 1,
            timestamp: 1234567890,
        };

        let mut buf = Vec::new();
        write_hello(&mut buf, &hello).unwrap();
        assert_eq!(&buf[..4], &HELLO_MAGIC.to_be_bytes());

        let back = read_hello(&mut buf.as_slice()).unwrap();
        assert_eq!(back, hello);
    }

    #[test]
    fn hello_with_foreign_magic_is_rejected() {
        let mut buf = vec![0u8; 6];
        buf[..4].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        assert!(read_hello(&mut buf.as_slice()).is_err());
    }

    #[test]
    fn frame_round_trip() {
        let payload = vec![1u8, 2, 3, 4, 5];
        let mut buf = Vec::new();
        write_frame(&mut buf, MessageType::ClusterConfig, &payload).unwrap();

        let frame = read_frame(&mut buf.as_slice()).unwrap();
        assert_eq!(frame.message_type, MessageType::ClusterConfig);
        assert_eq!(frame.payload, payload);
    }

    #[test]
    fn lz4_frame_is_decompressed() {
        let payload: Vec<u8> = (0..2000u32).map(|i| (i % 7) as u8).collect();
        let packed = lz4_flex::block::compress(&payload);

        let mut compressed = Vec::new();
        compressed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        compressed.extend_from_slice(&packed);

        let header = Header {
            r#type: MessageType::Index as i32,
            compression: MessageCompression::Lz4 as i32,
        };
        let mut buf = Vec::new();
        write_frame_with_header(&mut buf, &header, &compressed).unwrap();

        let frame = read_frame(&mut buf.as_slice()).unwrap();
        assert_eq!(frame.message_type, MessageType::Index);
        assert_eq!(frame.payload, payload);
    }

    #[test]
    fn oversized_length_is_rejected() {
        let header = Header {
            r#type: MessageType::Ping as i32,
            compression: MessageCompression::None as i32,
        };
        let header_bytes = header.encode_to_vec();
        let mut buf = Vec::new();
        buf.extend_from_slice(&(header_bytes.len() as u16).to_be_bytes());
        buf.extend_from_slice(&header_bytes);
        buf.extend_from_slice(&(MAX_MESSAGE_LENGTH as u32 + 1).to_be_bytes());

        assert!(read_frame(&mut buf.as_slice()).is_err());
    }
}