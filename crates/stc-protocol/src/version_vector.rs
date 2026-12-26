//! 版本向量：每台设备一个计数器。
//!
//! 一个版本包含另一个，当且仅当对对方提到的每台设备都有至少同样大的计数器；
//! 缺一台设备等于 0。互相包含 → Equal；一方包含另一方 → Newer / Older；
//! 互不包含 → Concurrent（两边各自改过，需要冲突处理）。
//!
//! 时间戳说明不了这件事：它只说明谁后写，不说明写的时候知不知道对方的版本。
//! 对照 Syncthing `lib/protocol/vector.go`。

use std::collections::BTreeMap;

/// 两个版本之间的关系。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionOrder {
    /// 两边是同一个版本。
    Equal,
    /// 左边包含右边的全部，并且更多。
    Newer,
    /// 右边包含左边的全部，并且更多。
    Older,
    /// 两边各自改过，互不知情。
    Concurrent,
}

/// 版本向量。键是设备的短 ID（`DeviceId::short_id`），值是计数器。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionVector {
    counters: BTreeMap<u64, u64>,
}

impl VersionVector {
    /// 空向量（比任何有版本的都旧）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 从 (设备, 计数器) 列表构造。同一设备出现多次时取最大值。
    pub fn from_counters<I>(entries: I) -> Self
    where
        I: IntoIterator<Item = (u64, u64)>,
    {
        let mut vector = Self::new();
        for (device, counter) in entries {
            vector.raise(device, counter);
        }
        vector
    }

    /// 某台设备的计数器；没有就是 0。
    #[must_use]
    pub fn get(&self, device: u64) -> u64 {
        self.counters.get(&device).copied().unwrap_or(0)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.counters.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.counters.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.counters
            .iter()
            .map(|(&device, &counter)| (device, counter))
    }

    /// 计数器只增不减：取较大的那个。
    fn raise(&mut self, device: u64, counter: u64) {
        let slot = self.counters.entry(device).or_insert(0);
        if counter > *slot {
            *slot = counter;
        }
    }

    /// 把某台设备的计数器加一（没有就从 1 开始）。
    pub fn bump(&mut self, device: u64) -> u64 {
        let next = self.get(device).saturating_add(1);
        self.counters.insert(device, next);
        next
    }

    /// 比较两个版本。
    #[must_use]
    pub fn compare(&self, other: &Self) -> VersionOrder {
        let left_contains_right = contains(&self.counters, &other.counters);
        let right_contains_left = contains(&other.counters, &self.counters);

        match (left_contains_right, right_contains_left) {
            (true, true) => VersionOrder::Equal,
            (true, false) => VersionOrder::Newer,
            (false, true) => VersionOrder::Older,
            (false, false) => VersionOrder::Concurrent,
        }
    }
}

fn contains(a: &BTreeMap<u64, u64>, b: &BTreeMap<u64, u64>) -> bool {
    b.iter()
        .all(|(device, value)| a.get(device).is_some_and(|known| known >= value))
}

impl VersionVector {
    /// 转成线格式的 `Vector`。
    #[must_use]
    pub fn to_proto(&self) -> crate::messages::Vector {
        crate::messages::Vector {
            counters: self
                .counters
                .iter()
                .map(|(&id, &value)| crate::messages::Counter { id, value })
                .collect(),
        }
    }

    /// 从线格式的 `Vector` 还原。
    #[must_use]
    pub fn from_proto(vector: &crate::messages::Vector) -> Self {
        Self::from_counters(vector.counters.iter().map(|c| (c.id, c.value)))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    const A: u64 = 0x1122_3344_5566_7788;
    const B: u64 = 0x99AA_BBCC_DDEE_FF00;

    fn vector(entries: &[(u64, u64)]) -> VersionVector {
        VersionVector::from_counters(entries.iter().copied())
    }

    #[test]
    fn equal_newer_older_and_concurrent() {
        let left = vector(&[(A, 3), (B, 7)]);
        assert_eq!(left.compare(&left.clone()), VersionOrder::Equal);

        let newer = vector(&[(A, 4), (B, 7)]);
        let older = vector(&[(A, 3), (B, 7)]);
        assert_eq!(newer.compare(&older), VersionOrder::Newer);
        assert_eq!(older.compare(&newer), VersionOrder::Older);

        let concurrent_a = vector(&[(A, 4), (B, 7)]);
        let concurrent_b = vector(&[(A, 3), (B, 8)]);
        assert_eq!(concurrent_a.compare(&concurrent_b), VersionOrder::Concurrent);
    }

    #[test]
    fn empty_vector_is_oldest() {
        let empty = VersionVector::new();
        let populated = vector(&[(A, 1)]);
        assert_eq!(empty.compare(&empty.clone()), VersionOrder::Equal);
        assert_eq!(populated.compare(&empty), VersionOrder::Newer);
        assert_eq!(empty.compare(&populated), VersionOrder::Older);
    }

    #[test]
    fn a_missing_device_counts_as_zero() {
        let one = vector(&[(A, 1), (B, 1)]);
        let two = vector(&[(A, 1)]);
        assert_eq!(one.compare(&two), VersionOrder::Newer);
        assert_eq!(two.compare(&one), VersionOrder::Older);
    }

    #[test]
    fn duplicate_devices_take_the_largest_counter() {
        let duplicates = vector(&[(A, 2), (A, 5)]);
        let canonical = vector(&[(A, 5)]);
        assert_eq!(duplicates.compare(&canonical), VersionOrder::Equal);
    }

    #[test]
    fn bump_increments_only_its_device() {
        let mut v = vector(&[(A, 3)]);
        assert_eq!(v.bump(A), 4);
        assert_eq!(v.bump(A), 5);
        assert_eq!(v.bump(B), 1);
        assert_eq!(v.get(A), 5);
        assert_eq!(v.get(B), 1);
    }
}