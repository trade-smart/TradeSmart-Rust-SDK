//! Log in with the browser flow: open the login page, paste the `code` the redirect carries, trade it for the day's
//! access token, and prove it with `profile()`.
//!
//! Needs `TRADESMART_CLIENT_ID`, `TRADESMART_APP_KEY` and `TRADESMART_SECRET_KEY` in the environment. The token is
//! valid until about 06:00 IST the next morning. This program never prints the token: to reuse a login, use the `tradesmart login` command
//! (`cargo install tradesmart-cli`; any TradeSmart SDK's login command saves the same login where `from_env` finds it),
//! or export `TRADESMART_ACCESS_TOKEN` yourself.
//!
//! ```text
//! cargo run -p examples --bin login
//! ```

use tradesmart::{AsyncTradeSmart, ClientOptions, Secret};

fn setting(name: &str) -> Result<String, Box<dyn std::error::Error>> {
    std::env::var(name).map_err(|_| format!("set {name} first").into())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client_id = setting("TRADESMART_CLIENT_ID")?;
    let options = ClientOptions::default()
        .app_key(setting("TRADESMART_APP_KEY")?)
        .secret_key(Secret::new(setting("TRADESMART_SECRET_KEY")?));
    let client = AsyncTradeSmart::new(client_id, options)?;

    println!("Open this page, log in, and copy the `code` from the address you are sent to:");
    println!("{}", client.login_url()?);
    println!("Paste the code and press Enter:");
    // Reading the terminal blocks, so it runs off the async worker.
    let code = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map(|_| line)
    })
    .await??;

    let token = client.generate_session(code.trim()).await?;
    println!("logged in; the token expires at {}", token.expires_at());

    let profile = client.profile().await?;
    if let Some(name) = &profile.uname {
        println!("hello, {name}");
    }
    client.close().await;
    Ok(())
}
