//! A fixed-size ring of samples with an exact quantile (the rings are at most
//! a thousand entries, so sorting a copy is cheaper than a sketch).

#[derive(Debug)]
pub(crate) struct Ring {
    buf: Vec<u64>,
    next: usize,
    cap: usize,
}

impl Ring {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            next: 0,
            cap: cap.max(1),
        }
    }

    pub(crate) fn push(&mut self, v: u64) {
        if self.buf.len() < self.cap {
            self.buf.push(v);
        } else if let Some(slot) = self.buf.get_mut(self.next) {
            *slot = v;
        }
        self.next = (self.next + 1) % self.cap;
    }

    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }

    /// The `per_mille / 1000` quantile (nearest rank), `None` when empty.
    pub(crate) fn quantile(&self, per_mille: usize) -> Option<u64> {
        if self.buf.is_empty() {
            return None;
        }
        let mut v = self.buf.clone();
        v.sort_unstable();
        let rank = (v.len() - 1).saturating_mul(per_mille.min(1000)) / 1000;
        v.get(rank).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles_and_wrap() {
        let mut r = Ring::new(10);
        assert_eq!(r.quantile(500), None);
        for v in 1..=10 {
            r.push(v);
        }
        assert_eq!(r.quantile(0), Some(1));
        assert_eq!(r.quantile(1000), Some(10));
        for v in 100..110 {
            r.push(v);
        }
        assert_eq!(r.len(), 10);
        assert_eq!(r.quantile(0), Some(100));
    }
}
