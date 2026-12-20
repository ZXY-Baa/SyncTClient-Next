//! Syncthing 的设备 ID。
//!
//! 设备 ID 是设备证书（DER 编码）的 SHA-256。文本形式：32 字节 → 52 个
//! Base32 字符 → 每 13 个字符后加一个 Luhn-32 校验字符（共 56 个）→
//! 每 7 个字符一组，组间用 `-` 隔开。
//!
//! 与 Syncthing 的 `lib/protocol/deviceid.go`、`luhn.go` 一致。

use std::fmt;
use std::str::FromStr;

use sha2::{Digest, Sha256};

/// Base32 字母表（RFC 4648，无填充）。
const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// 一个 Syncthing 设备 ID。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId([u8; 32]);

impl DeviceId {
    /// 原始字节数。
    pub const LENGTH: usize = 32;

    /// 全零的 ID，表示「没有」。
    pub const ZERO: Self = Self([0u8; 32]);

    /// 从 32 个原始字节构造。
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// 由证书的 DER 编码算出设备 ID。
    #[must_use]
    pub fn from_certificate_der(der: &[u8]) -> Self {
        let digest: [u8; 32] = Sha256::digest(der).into();
        Self(digest)
    }

    /// 原始字节。
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// 是不是全零的 ID。
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0 == [0u8; 32]
    }

    /// 前 64 位，按大端读。版本向量里的设备号就是它。
    #[must_use]
    pub fn short_id(&self) -> u64 {
        let mut first = [0u8; 8];
        first.copy_from_slice(&self.0[..8]);
        u64::from_be_bytes(first)
    }

    /// 日志里用的 7 个字符。
    #[must_use]
    pub fn short(&self) -> String {
        base32_encode(&self.0[..8])[..7].to_owned()
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_zero() {
            return Ok(());
        }
        f.write_str(&chunkify(&luhnify(&base32_encode(&self.0))))
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({self})")
    }
}

impl FromStr for DeviceId {
    type Err = ParseDeviceIdError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut s = text.trim().trim_end_matches('=').to_ascii_uppercase();
        // 常见的手误，Syncthing 自己也接受。
        s = s.replace('0', "O").replace('1', "I").replace('8', "B");
        s = s.replace('-', "").replace(' ', "");

        let body = match s.len() {
            56 => unluhnify(&s)?,
            52 => s,
            n => {
                return Err(ParseDeviceIdError(format!(
                    "设备 ID 长度 {n} 不对（去掉分隔符后应是 52 或 56 个字符）"
                )));
            }
        };

        let raw = base32_decode(&body)?;
        let bytes: [u8; 32] = raw.try_into().map_err(|raw: Vec<u8>| {
            ParseDeviceIdError(format!("解码后是 {} 字节，不是 32 字节", raw.len()))
        })?;

        Ok(Self(bytes))
    }
}

/// 解析设备 ID 失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseDeviceIdError(String);

impl fmt::Display for ParseDeviceIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseDeviceIdError {}

// ---------------------------------------------------------------- Base32

fn base32_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() * 8 / 5 + 1);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;

    for &byte in data {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
        buffer &= (1 << bits) - 1;
    }

    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }

    out
}

fn base32_decode(s: &str) -> Result<Vec<u8>, ParseDeviceIdError> {
    let mut out = Vec::with_capacity(s.len() * 5 / 8);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;

    for ch in s.chars() {
        let value = ALPHABET
            .iter()
            .position(|&c| c as char == ch)
            .ok_or_else(|| ParseDeviceIdError(format!("字符 '{ch}' 不属于 Base32 字母表")))?;
        buffer = (buffer << 5) | value as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }

    Ok(out)
}

// ---------------------------------------------------------------- 校验字符
//
// 不是真正的 Luhn：Syncthing 用的是自己的一套（lib/protocol/luhn.go）。

fn luhn32(s: &str) -> Option<char> {
    let n: u32 = 32;
    let mut factor: u32 = 1;
    let mut sum: u32 = 0;

    for ch in s.chars() {
        let codepoint = ALPHABET.iter().position(|&c| c as char == ch)? as u32;
        let mut addend = factor * codepoint;
        factor = if factor == 2 { 1 } else { 2 };
        addend = addend / n + addend % n;
        sum += addend;
    }

    Some(ALPHABET[((n - sum % n) % n) as usize] as char)
}

/// 52 个字符 → 56 个：每 13 个字符后面跟一个校验字符。
fn luhnify(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(56);

    for part in chars.chunks(13) {
        let part: String = part.iter().collect();
        out.push_str(&part);
        if let Some(check) = luhn32(&part) {
            out.push(check);
        }
    }

    out
}

/// 56 个字符 → 52 个，并核对每组的校验字符。
fn unluhnify(s: &str) -> Result<String, ParseDeviceIdError> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(52);

    for (group, block) in chars.chunks(14).enumerate() {
        let part: String = block[..13].iter().collect();
        let expected = luhn32(&part)
            .ok_or_else(|| ParseDeviceIdError("设备 ID 里有不属于 Base32 字母表的字符".to_owned()))?;
        if block[13] != expected {
            return Err(ParseDeviceIdError(format!(
                "第 {} 组的校验字符不对（应为 '{expected}'）",
                group + 1
            )));
        }
        out.push_str(&part);
    }

    Ok(out)
}

/// 56 个字符，每 7 个一组，组间用 `-` 隔开。
fn chunkify(s: &str) -> String {
    s.as_bytes()
        .chunks(7)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTOR: &str = "AAAQEAY-EAUDAOB-CAJBIFQ-YDIOB4B-IBCEQTC-QKRMFYX-YDENBWH-A5DYPQG";

    fn sequential() -> DeviceId {
        let mut bytes = [0u8; 32];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = i as u8;
        }
        DeviceId::from_bytes(bytes)
    }

    #[test]
    fn text_form_matches_the_reference() {
        let id = sequential();
        assert_eq!(id.to_string(), VECTOR);
        assert_eq!(id.short(), "AAAQEAY");
        assert_eq!(id.short_id(), 0x0001_0203_0405_0607);
    }

    #[test]
    fn parses_its_own_text() {
        let id: DeviceId = VECTOR.parse().unwrap();
        assert_eq!(id, sequential());
    }

    #[test]
    fn parses_lowercase_dashes_spaces_and_lookalikes() {
        let lower = VECTOR.to_lowercase().replace('-', "");
        assert_eq!(lower.parse::<DeviceId>().unwrap(), sequential());
        let spaced = VECTOR.replace('-', " ");
        assert_eq!(spaced.parse::<DeviceId>().unwrap(), sequential());
        let confused = lower.replace('o', "0").replace('i', "1");
        assert_eq!(confused.parse::<DeviceId>().unwrap(), sequential());
    }

    #[test]
    fn a_broken_check_digit_is_rejected() {
        let mut chars: Vec<char> = VECTOR.chars().collect();
        let last = chars.len() - 1;
        chars[last] = if chars[last] == 'A' { 'B' } else { 'A' };
        let broken: String = chars.into_iter().collect();
        assert!(broken.parse::<DeviceId>().is_err());
    }

    #[test]
    fn wrong_length_is_rejected() {
        assert!("AAAA".parse::<DeviceId>().is_err());
        assert!("".parse::<DeviceId>().is_err());
    }

    #[test]
    fn zero_id_displays_as_empty() {
        assert_eq!(DeviceId::ZERO.to_string(), "");
        assert!(DeviceId::ZERO.is_zero());
    }
}