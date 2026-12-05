use crate::root::Root;

#[derive(Debug)]
pub struct BootstrapSystem {
    pub root: Root,
}

impl BootstrapSystem {
    pub fn new(root: Root) -> Self {
        Self { root }
    }

    pub fn initialize(&self) -> anyhow::Result<()> {
        self.root.create_layout()
    }
}
