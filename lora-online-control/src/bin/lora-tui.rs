use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "lora-tui", about = "Interactive terminal UI that attaches to a running LoRa Online Control")]
struct Args {
    /// Base URL of LoRa Online Control's web server to attach to.
    #[arg(long, env = "LOC_SERVER_URL", default_value = "http://127.0.0.1:8080")]
    server_url: String,

    /// Where raw sends (anything typed that isn't a /command) go until
    /// /dest changes it; 65535 = broadcast.
    #[arg(long, default_value_t = 0xFFFF)]
    dest: u16,
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .format_timestamp(None)
        .init();

    let args = Args::parse();
    lora_online_control::backend::attach(&args.server_url, args.dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_default_server_is_8080() {
        let args = Args::parse_from(["lora-tui"]);
        assert_eq!(args.server_url, "http://127.0.0.1:8080");
        assert_eq!(args.dest, 0xFFFF, "raw sends broadcast until /dest is set");
    }
}
