#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    portal_api::run().await.map_err(Into::into)
}
