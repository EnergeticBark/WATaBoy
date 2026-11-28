enum TransferState {
    None,
    Prepare,
    Flush,
}

pub struct Dma {
    state: TransferState,
}

impl Dma {
    pub fn is_active(&self) -> bool {
        !matches!(self.state, TransferState::None)
    }
}

impl Default for Dma {
    fn default() -> Self {
        Self {
            state: TransferState::None,
        }
    }
}