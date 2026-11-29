//! [`Kept`]: what a reclaim could not free yet, and why.

/// The old values a [`reclaim_kept`](crate::Publisher::reclaim_kept) (or a
/// [`Collector::tick`](crate::Collector::tick)) could not free, by the reason
/// they were kept.
///
/// Every count is of old values, not readers. Nothing here is an error: a
/// loan held for one iteration routinely keeps one value for one publish.
/// What a count that stays high means is the caller's call; the cell does
/// not know the caller's loop, and does not guess it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kept {
    pub(crate) on_loan: usize,
    pub(crate) on_loan_since_last_scan: usize,
    pub(crate) mid_lend: usize,
}

impl Kept {
    /// Old values still waiting, whatever the reason: the same count as
    /// [`retired_len`](crate::Publisher::retired_len) right after the scan.
    pub fn total(&self) -> usize {
        self.on_loan + self.mid_lend
    }

    /// Whether everything old was freed.
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// Old values some reader's slot still announces: a live
    /// [`Loan`](crate::Loan), or the value a
    /// [`lend_cached`](crate::Reader::lend_cached) left announced.
    ///
    /// A value both announced and possibly about to be loaded by a reader
    /// paused mid-lend counts here, not in [`mid_lend`](Self::mid_lend).
    pub fn on_loan(&self) -> usize {
        self.on_loan
    }

    /// Of [`on_loan`](Self::on_loan), the values held by a loan that was
    /// already alive at the previous scan: the previous `publish`, or the
    /// previous `reclaim` that found anything to free.
    ///
    /// It compares a loan's life with the time between scans, not with
    /// the caller's loop. A loan held for one iteration counts here whenever
    /// the writer scans more than once in that iteration; a loan held for
    /// many does too. Read it against your own publish rate.
    ///
    /// Two cases it does not tell apart:
    ///
    /// - A loan that was [`mem::forget`](std::mem::forget)ed, and the value
    ///   an idle [`lend_cached`](crate::Reader::lend_cached) reader left
    ///   announced, count here until their reader next lends,
    ///   [`release`](crate::Reader::release)s or drops.
    /// - Republishing an `Arc` that is still waiting as an old value (one
    ///   kept since it was last current) gives both the same address. A new
    ///   loan on the current one then makes the old entry count here too.
    pub fn on_loan_since_last_scan(&self) -> usize {
        self.on_loan_since_last_scan
    }

    /// Old values kept because a reader was caught between claiming and
    /// announcing (preempted mid-[`lend`](crate::Reader::lend)), and so might
    /// still load one of them.
    pub fn mid_lend(&self) -> usize {
        self.mid_lend
    }

    pub(crate) fn add(&mut self, other: Kept) {
        self.on_loan += other.on_loan;
        self.on_loan_since_last_scan += other.on_loan_since_last_scan;
        self.mid_lend += other.mid_lend;
    }
}
