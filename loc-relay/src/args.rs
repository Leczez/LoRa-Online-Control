use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "loc-relay", about = "LoRa Online Control relay: stores and forwards remote gateways' punches and commands per competition ID")]
pub struct Args {
    /// Address:port of the HTTP server (Caddy in front of it does HTTPS).
    #[arg(long, env = "LOC_RELAY_LISTEN", default_value = "0.0.0.0:8081")]
    pub listen: String,

    /// The database (SQLite) holding the punches not yet fetched by a local server.
    #[arg(long, env = "LOC_RELAY_DB", default_value = "/var/lib/loc-relay/relay.db")]
    pub db: String,
}
