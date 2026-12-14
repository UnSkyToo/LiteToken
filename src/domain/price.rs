#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rates {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_extended: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriceError {
    UnknownModel,
    MissingCounts,
    InvalidCounts,
    MissingRate,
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
    pub amount: Result<u128, PriceError>,
    pub rates: Option<Rates>,
}
