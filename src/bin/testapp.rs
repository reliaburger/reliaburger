//! TestApp — a configurable HTTP server for demos and testing.
//!
//! Wraps the library's `TestApp` as a standalone binary. Useful for
//! running with ProcessGrill via the `command` field in app configs.
//!
//! `bun testapp` runs the same code, so a cluster node needs nothing but
//! `bun` on its PATH. This binary stays for local demos and for configs that
//! already reference it.
//!
//! Modes:
//!   healthy           — always returns 200
//!   unhealthy-after N — returns 200 for N requests, then 500
//!   hang              — accepts connections, never responds
//!   exit-after N      — exits cleanly after N requests
//!   slow DELAY_MS     — responds after a delay
//!   alloc MIB         — holds MIB megabytes resident, otherwise healthy
//!   shop-web, shop-db, loadgen — the agent benchmark's shop (#1679),
//!                       configured by environment variables; see
//!                       `reliaburger::bun::testapp::shop`

use clap::Parser;
use reliaburger::bun::testapp::run_until_interrupted;

#[derive(Parser)]
#[command(name = "testapp", version, about = "Configurable test HTTP server")]
struct Cli {
    /// Behaviour: healthy, unhealthy-after, hang, exit-after, slow, alloc,
    /// shop-web, shop-db, loadgen.
    #[arg(long, default_value = "healthy")]
    mode: String,

    /// Port to listen on.
    #[arg(long, default_value = "8080")]
    port: u16,

    /// Request count for unhealthy-after and exit-after.
    #[arg(long, default_value = "5")]
    count: u32,

    /// Delay in milliseconds for slow mode.
    #[arg(long, default_value = "3000")]
    delay: u64,

    /// Resident megabytes for alloc mode.
    #[arg(long, default_value = "64")]
    alloc_mib: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // One parser and one runner, shared with `bun testapp`. The two used to
    // have separate match arms and had already drifted — this binary
    // silently lacked `exit-after`, which the library had supported for
    // some time.
    if let Err(message) =
        run_until_interrupted(&cli.mode, cli.port, cli.count, cli.delay, cli.alloc_mib).await
    {
        eprintln!("testapp: {message}");
        std::process::exit(1);
    }
    Ok(())
}
