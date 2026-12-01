use openshop::prelude::*;

#[derive(ProviderConfig)]
struct Warehouse {
    #[field(dynamic)]
    token: String,
}

#[provider]
impl Warehouse {
    pub async fn ping(&self) -> Result<String> {
        Ok(self.token.clone())
    }
}

fn main() {}
