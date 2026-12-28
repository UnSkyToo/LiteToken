#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rates {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_extended: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PriceBasis {
    Recorded,
    Reference,
    ReviewZero,
    ReviewLuna,
}

impl PriceBasis {
    pub(crate) fn is_review(self) -> bool {
        matches!(self, Self::ReviewZero | Self::ReviewLuna)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UsagePrice {
    pub basis: PriceBasis,
    pub amount: u128,
    pub rates: Option<Rates>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ZeroReason {
    Logged,
    Quoted,
    ReviewPolicy,
    EstimateFailed,
}

impl UsagePrice {
    // Only a successful quote retains its actual (possibly vendor fallback)
    // rates. Recorded amounts and the free review policy need no rate card.
    pub fn zero_reason(&self) -> Option<ZeroReason> {
        match (self.basis, self.rates) {
            (PriceBasis::Recorded, _) => (self.amount == 0).then_some(ZeroReason::Logged),
            (PriceBasis::ReviewZero, _) => Some(ZeroReason::ReviewPolicy),
            (_, Some(_)) => (self.amount == 0).then_some(ZeroReason::Quoted),
            (_, None) => Some(ZeroReason::EstimateFailed),
        }
    }
}
