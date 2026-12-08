use clap::Parser;
use lora_online_control::Args;

fn load_env_file(path: &str) {
    if let Ok(content) = std::fs::read_to_string(path) {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((key, val)) = line.split_once('=') {
                let key = key.trim();
                let val = val.trim();
                if std::env::var(key).is_err() {
                    unsafe { std::env::set_var(key, val) };
                }
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    load_env_file("/etc/lora-online-control/env");

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .format_timestamp(None)
        .init();

    // 0.4.x setting names still work during 0.5.x (legacy_env.rs).
    let (legacy, used) = lora_online_control::legacy_env::apply(|k| std::env::var(k).ok());
    for ((key, value), old) in legacy.into_iter().zip(used) {
        log::warn!("setting {old} is the 0.4.x name of {key}: rename it in the settings file");
        unsafe { std::env::set_var(key, value) };
    }

    let args = Args::parse();

    log::info!(
        "lora-online-control {} starting on SPI (reset pin {}) addr {} freq {}MHz sf {} bw {}Hz",
        lora_online_control::version::VERSION, args.reset_pin, args.addr, args.freq, args.sf, args.bw_hz
    );
    lora_online_control::backend::run(args)
}
