use std::sync::Arc;

use clap::Parser;
use loc_relay::relay::Relay;

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .format_timestamp(None)
        .init();
    let args = loc_relay::args::Args::parse();
    log::info!("loc-relay {} starting (database {})", loc_relay::VERSION, args.db);
    let relay = Arc::new(Relay::open(std::path::Path::new(&args.db))?);
    // IDs with nothing stored and no sync for 30 days are forgotten, hourly.
    let sweeper = Arc::clone(&relay);
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let n = sweeper.forget_idle(now);
        if n > 0 {
            log::info!("forgot {n} idle competition IDs");
        }
    });
    loc_relay::web::serve(relay, &args.listen)
}
