use openshop::prelude::*;

#[derive(ProviderConfig)]
struct Warehouse {
    #[field(dynamic)]
    token: String,
}

#[provider]
impl Warehouse {
    #[loader]
    async fn load(&self) -> Result<Self> {
        Ok(Self { token: self.token.clone() })
    }
}

fn main() {}
