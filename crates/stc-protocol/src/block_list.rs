//! 块列表：Syncthing 把文件切成块，每块一个 SHA-256。
//!
//! 块大小从 128 KiB 起，文件大到 2000 个块装不下时翻倍，封顶 16 MiB。
//! 比较是严格的 `<`：正好 2000 × 块大小 时已经选下一档。
//! 对照 Syncthing `lib/protocol/blocksize.go`、`blocks.go`。

use std::io::{self, Read};

use sha2::{Digest, Sha256};

/// 最小块大小：128 KiB。
pub const MIN_BLOCK_SIZE: u32 = 128 * 1024;

/// 最大块大小：16 MiB。
pub const MAX_BLOCK_SIZE: u32 = 16 * 1024 * 1024;

/// 每个块大小的目标块数。
const DESIRED_BLOCKS: u64 = 2000;

/// 一个块。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub offset: u64,
    pub size: u32,
    pub hash: [u8; 32],
}

/// 一个文件的块列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockList {
    pub block_size: u32,
    pub blocks: Vec<Block>,
    /// 所有块哈希（32 字节）依次拼接后的 SHA-256。
    pub blocks_hash: [u8; 32],
}

/// 一个文件该用多大的块。
#[must_use]
pub fn block_size_for(size: u64) -> u32 {
    let mut block_size = MIN_BLOCK_SIZE;
    while block_size < MAX_BLOCK_SIZE {
        if size < DESIRED_BLOCKS * u64::from(block_size) {
            return block_size;
        }
        block_size *= 2;
    }
    MAX_BLOCK_SIZE
}

/// 读 `size` 个字节，算出块列表。
///
/// 空文件得到一个大小为 0 的块（哈希是空串的 SHA-256），不是空列表——
/// Syncthing 会拒绝「有文件但没有块列表」的声明。
pub fn hash_blocks<R: Read>(mut reader: R, size: u64) -> io::Result<BlockList> {
    let block_size = block_size_for(size);
    let capacity = usize::try_from(size.div_ceil(u64::from(block_size))).unwrap_or(0);
    let mut blocks = Vec::with_capacity(capacity);
    let mut over_all = Sha256::new();
    let mut buffer = vec![0u8; block_size as usize];
    let mut offset = 0u64;

    while offset < size {
        let want = (size - offset).min(u64::from(block_size)) as usize;
        reader.read_exact(&mut buffer[..want])?;
        let hash: [u8; 32] = Sha256::digest(&buffer[..want]).into();
        over_all.update(hash);
        blocks.push(Block {
            offset,
            size: want as u32,
            hash,
        });
        offset += want as u64;
    }

    if size == 0 {
        let hash: [u8; 32] = Sha256::digest(b"").into();
        over_all.update(hash);
        blocks.push(Block {
            offset: 0,
            size: 0,
            hash,
        });
    }

    let blocks_hash: [u8; 32] = over_all.finalize().into();
    Ok(BlockList {
        block_size,
        blocks,
        blocks_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256(data: &[u8]) -> [u8; 32] {
        Sha256::digest(data).into()
    }

    #[test]
    fn block_size_boundaries() {
        assert_eq!(block_size_for(0), 128 * 1024);
        assert_eq!(block_size_for(1), 128 * 1024);
        assert_eq!(block_size_for(262_143_999), 128 * 1024);
        assert_eq!(block_size_for(262_144_000), 256 * 1024);
        assert_eq!(block_size_for(2000 * 256 * 1024 - 1), 256 * 1024);
        assert_eq!(block_size_for(2000 * 256 * 1024), 512 * 1024);
        assert_eq!(block_size_for(u64::MAX), 16 * 1024 * 1024);
    }

    #[test]
    fn empty_file_has_one_empty_block() {
        let list = hash_blocks(&[0u8; 0][..], 0).unwrap();
        assert_eq!(list.block_size, 128 * 1024);
        assert_eq!(list.blocks.len(), 1);
        assert_eq!(list.blocks[0].offset, 0);
        assert_eq!(list.blocks[0].size, 0);
        assert_eq!(list.blocks[0].hash, sha256(b""));
        assert_eq!(list.blocks_hash, sha256(&list.blocks[0].hash));
    }

    #[test]
    fn splits_into_blocks_and_hashes_them() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let list = hash_blocks(&data[..], data.len() as u64).unwrap();

        assert_eq!(list.block_size, 128 * 1024);
        assert_eq!(list.blocks.len(), 3);
        assert_eq!(list.blocks[0].offset, 0);
        assert_eq!(list.blocks[0].size, 131_072);
        assert_eq!(list.blocks[1].offset, 131_072);
        assert_eq!(list.blocks[2].offset, 262_144);
        assert_eq!(list.blocks[2].size, 300_000 - 262_144);

        assert_eq!(list.blocks[0].hash, sha256(&data[..131_072]));
        assert_eq!(list.blocks[2].hash, sha256(&data[262_144..]));

        let mut joined = Vec::new();
        for block in &list.blocks {
            joined.extend_from_slice(&block.hash);
        }
        assert_eq!(list.blocks_hash, sha256(&joined));
    }

    #[test]
    fn a_short_stream_is_an_error() {
        let result = hash_blocks(&[0u8; 10][..], 100);
        assert!(result.is_err());
    }
}