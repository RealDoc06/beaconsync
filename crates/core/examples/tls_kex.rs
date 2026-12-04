//! Prints the TLS key exchange the shared HTTP client negotiates, as seen by Cloudflare.
//! Expect `kex=X25519MLKEM768` (post-quantum hybrid). Needs network:
//!   cargo run -p beacon-core --example tls_kex
#[tokio::main]
async fn main() -> beacon_core::Result<()> {
    let trace = beacon_core::http().get("https://cloudflare.com/cdn-cgi/trace").send().await?.error_for_status()?.text().await?;
    let kex = trace.lines().find(|l| l.starts_with("kex=")).unwrap_or("kex=<missing>");
    println!("{kex}");
    Ok(())
}
