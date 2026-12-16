//! Dense 32-bit sizes with a sorted side table for large files. Unknown sizes
//! remain distinct from both zero and every valid u64 file size.
use crate::model::SIZE_UNKNOWN;

pub(crate) const LARGE: u32 = u32::MAX - 1;
const UNKNOWN: u32 = u32::MAX;

#[derive(Clone, Default)]
pub struct SizeColumn {
    small: Vec<u32>,
    large: Vec<(u32, u64)>,
}

impl SizeColumn {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(n: usize) -> Self {
        Self {
            small: Vec::with_capacity(n),
            large: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.small.len()
    }
    pub fn is_empty(&self) -> bool {
        self.small.is_empty()
    }
    pub fn capacity(&self) -> usize {
        self.small.capacity()
    }

    #[inline]
    pub fn get(&self, node: usize) -> u64 {
        let value = self.small[node];
        if value < LARGE {
            return value as u64;
        }
        if value == UNKNOWN {
            return SIZE_UNKNOWN;
        }
        let i = self
            .large
            .binary_search_by_key(&(node as u32), |&(n, _)| n)
            .expect("missing large file size");
        self.large[i].1
    }

    pub fn push(&mut self, value: u64) {
        let node = self.small.len() as u32;
        self.small.push(Self::encode(value));
        if value != SIZE_UNKNOWN && value >= LARGE as u64 {
            self.large.push((node, value));
        }
    }

    pub fn set(&mut self, node: usize, value: u64) {
        let encoded = Self::encode(value);
        if self.small[node] == LARGE || encoded == LARGE {
            match self.large.binary_search_by_key(&(node as u32), |&(n, _)| n) {
                Ok(i) if encoded == LARGE => self.large[i].1 = value,
                Ok(i) => {
                    self.large.remove(i);
                }
                Err(i) if encoded == LARGE => self.large.insert(i, (node as u32, value)),
                Err(_) => unreachable!(),
            }
        }
        self.small[node] = encoded;
    }

    fn encode(value: u64) -> u32 {
        if value == SIZE_UNKNOWN {
            UNKNOWN
        } else if value >= LARGE as u64 {
            LARGE
        } else {
            value as u32
        }
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        (0..self.len()).map(|i| self.get(i))
    }
    pub fn shrink_to_fit(&mut self) {
        self.small.shrink_to_fit();
        self.large.shrink_to_fit();
    }
    pub fn reserve_exact(&mut self, extra: usize) {
        self.small.reserve_exact(extra);
    }
    pub fn heap_bytes(&self) -> usize {
        self.small.capacity() * 4 + self.large.capacity() * std::mem::size_of::<(u32, u64)>()
    }
    pub(crate) fn small(&self) -> &[u32] {
        &self.small
    }
    pub(crate) fn large(&self) -> &[(u32, u64)] {
        &self.large
    }
    pub(crate) fn from_parts(small: Vec<u32>, large: Vec<(u32, u64)>) -> Self {
        Self { small, large }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_sizes_and_unknown_survive_updates_in_both_directions() {
        let mut sizes = SizeColumn::new();
        let values = [
            0,
            LARGE as u64 - 1,
            LARGE as u64,
            u32::MAX as u64,
            1u64 << 40,
            u64::MAX - 1,
            SIZE_UNKNOWN,
        ];
        for v in values {
            sizes.push(v);
        }
        assert_eq!(sizes.iter().collect::<Vec<_>>(), values);
        for (i, v) in values.into_iter().rev().enumerate() {
            sizes.set(i, v);
        }
        assert_eq!(
            sizes.iter().collect::<Vec<_>>(),
            values.into_iter().rev().collect::<Vec<_>>()
        );
        for i in 0..sizes.len() {
            sizes.set(i, SIZE_UNKNOWN);
        }
        assert!(sizes.large.is_empty());
        assert!(sizes.iter().all(|v| v == SIZE_UNKNOWN));
    }
}
