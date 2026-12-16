/// A stream address representable by the binary. Genesis selects the number
/// of these addresses that belong to one history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId(u8);

/// The fixed set of streams sealed in a history's genesis: the operator
/// stream 0, the business streams, and last the scheduler stream that carries
/// the engine's own `FireDue` triggers. At least one business stream exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamCount(u8);

impl StreamCount {
    pub const DEFAULT: Self = Self(64);
    /// The operator, one business and the scheduler stream.
    pub const MIN: u32 = 3;

    pub const fn new(raw: u32) -> Option<Self> {
        if raw >= Self::MIN && raw <= StreamId::MAX_COUNT as u32 { Some(Self(raw as u8)) } else { None }
    }

    /// The last stream. No client or admin submission is admitted on it.
    pub const fn scheduler(self) -> StreamId {
        StreamId(self.0 - 1)
    }

    /// A stream of this set that is neither the operator nor the scheduler stream.
    pub const fn is_business(self, stream: StreamId) -> bool {
        stream.0 != StreamId::OPERATOR.0 && stream.0 < self.0 - 1
    }

    pub const fn get(self) -> usize {
        self.0 as usize
    }

    pub const fn contains(self, stream: StreamId) -> bool {
        stream.0 < self.0
    }

    pub fn all(self) -> impl ExactSizeIterator<Item = StreamId> {
        (0..self.0).map(StreamId)
    }
}

impl StreamId {
    pub const MAX_COUNT: usize = 128;
    pub const OPERATOR: Self = Self(0);

    pub const fn new(raw: u32) -> Option<Self> {
        if raw < Self::MAX_COUNT as u32 { Some(Self(raw as u8)) } else { None }
    }

    pub const fn business(raw: u32) -> Option<Self> {
        if raw == 0 { None } else { Self::new(raw) }
    }

    pub const fn get(self) -> u32 {
        self.0 as u32
    }

    pub const fn is_operator(self) -> bool {
        self.0 == Self::OPERATOR.0
    }
}
