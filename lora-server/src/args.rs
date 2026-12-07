use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "lora-server", about = "LoRa daemon: radio I/O, SportIdent reading, punch buffering")]
pub struct Args {
    /// RESET GPIO pin for the SPI radio (BCM, Raspberry Pi only)
    #[arg(long, env = "LORA_RESET_PIN", default_value_t = 25)]
    pub reset_pin: u8,

    /// Optional DIO0 GPIO pin (BCM, Raspberry Pi only). When set, TX/CAD
    /// completion is detected by polling this pin directly instead of
    /// IRQ_FLAGS over SPI — cheaper per check, since it's a plain GPIO read
    /// rather than an SPI transaction. Requires physically wiring the
    /// module's DIO0 pin to this GPIO; omit to keep polling over SPI as
    /// before (no extra wiring needed).
    #[arg(long, env = "LORA_DIO0_PIN")]
    pub dio0_pin: Option<u8>,

    /// LoRa spreading factor for the SPI radio (7-12). Defaults to 11 — see
    /// docs/protocols/lora_online_control_protocol.md's "RF Parameters"
    /// section for the range-vs-airtime tradeoff behind this choice
    /// (SF11@125kHz over the extreme SF12/7.8kHz, and well past SF7's short
    /// range). LowDataRateOptimize is computed automatically from SF+BW, no
    /// separate setting needed. Commissioning-time only, like sync word and
    /// frequency — not remotely changeable, since a bad value here can leave
    /// a node unable to hear its own "undo" command.
    #[arg(long, env = "LORA_SF", default_value_t = 11)]
    pub sf: u8,

    /// LoRa bandwidth in Hz for the SPI radio (e.g. 125000)
    #[arg(long, env = "LORA_BW_HZ", default_value_t = 125_000)]
    pub bw_hz: u32,

    /// LoRa coding rate denominator for the SPI radio (5-8, meaning 4/5..4/8)
    #[arg(long, env = "LORA_CR", default_value_t = 5)]
    pub cr: u8,

    /// LoRa sync word for the SPI radio (decimal; default 18 = 0x12) — this
    /// is now the *only* guard against accidental cross-talk with another
    /// event running this same open-source firmware nearby (a plaintext
    /// "network ID" prefix used to do this at the application layer, on
    /// every single frame; removed since the sync word already does the
    /// same job for free at the radio's own hardware level — a mismatched
    /// sync word is rejected during preamble detection, before the chip
    /// even demodulates the payload). Every node and base station in one
    /// deployment must use the same value, and — since 0x12 is a very
    /// commonly used default across LoRa projects generally, not unique to
    /// this one — **change this to something else for a real deployment**,
    /// not just when you happen to notice interference. Not a security
    /// mechanism either way, just collision avoidance.
    #[arg(long, env = "LORA_SYNC_WORD", default_value_t = 18)]
    pub sync_word: u8,

    /// Frequency in MHz, decimals allowed (410-493 or 850-930). Default
    /// 433.92 sits mid-band in the EU 433.05-434.79MHz SRD band, so a
    /// 125kHz-wide signal stays inside it (433.0 straddled the lower edge).
    #[arg(long, env = "LORA_FREQ", default_value_t = 433.92)]
    pub freq: f64,

    /// Node address (0-65535)
    #[arg(long, env = "LORA_ADDR", default_value_t = 0)]
    pub addr: u16,

    /// Destination address for sent messages (0-65535). For a node acting
    /// as a relay (--relay), this also doubles as the next hop for traffic
    /// it forwards on behalf of other nodes.
    #[arg(long, env = "LORA_DEST", default_value_t = 1)]
    pub dest: u16,

    /// Act as a relay: forward punches/acks/commands this node receives
    /// that aren't its own, on toward --dest, rather than treating itself
    /// as the final consumer. A node can be a relay and still have its own
    /// local SI reader — the two roles are independent (see the "Relay
    /// Nodes" section of docs/protocols/lora_online_control_protocol.md).
    #[arg(long, env = "LORA_RELAY", default_value_t = false)]
    pub relay: bool,

    /// TX power in dBm (2-20; the driver clamps to that range). Default 10
    /// is the EU limit (10mW ERP) for the 433.05-434.79MHz band — with an
    /// antenna gain above 0dBd, lower this to stay legal.
    #[arg(long, env = "LORA_POWER", default_value_t = 10)]
    pub power: u8,

    /// Heartbeat interval in seconds (0 to disable)
    #[arg(long, env = "LORA_HEARTBEAT_INTERVAL", default_value_t = 60)]
    pub heartbeat_interval: u64,

    /// Address:port this daemon's own GET /health check server binds, so
    /// roc-server (or an operator) can confirm it's alive over the network —
    /// separate from the LoRa radio link's own liveness signal.
    #[arg(long, env = "LORA_HEALTH_LISTEN", default_value = "0.0.0.0:8081")]
    pub health_listen: String,

    /// roc-server's health-check URL (e.g. http://100.x.y.z:8080/health).
    /// If unset, this daemon doesn't check roc-server's reachability at all
    /// (it still serves its own /health regardless).
    #[arg(long, env = "LORA_ROC_HEALTH_URL")]
    pub roc_health_url: Option<String>,

    /// How often to check roc-server's health endpoint, in seconds.
    #[arg(long, env = "LORA_HEALTH_CHECK_INTERVAL_SECS", default_value_t = 30)]
    pub health_check_interval_secs: u64,

    /// Address:port for the browser-facing status dashboard (node health,
    /// packet log, send-a-test-punch form) — separate from --health-listen,
    /// which is deliberately minimal/machine-readable only.
    #[arg(long, env = "LORA_WEB_LISTEN", default_value = "0.0.0.0:8082")]
    pub web_listen: String,

    /// Path to the persistent punch buffer (SQLite). Every punch, local or
    /// remote, is recorded here before anything else happens to it.
    #[arg(long, env = "LORA_PUNCH_DB", default_value = "/var/lib/lora-server/punches.db")]
    pub punch_db: String,

    /// URL of the remote roc-server's ingestion endpoint (e.g.
    /// http://100.x.y.z:8080/punches). If unset, punches are still buffered
    /// locally but never pushed anywhere.
    #[arg(long, env = "LORA_PUSH_TO")]
    pub push_to: Option<String>,

    /// How often the background pusher checks the buffer for unsent punches.
    #[arg(long, env = "LORA_PUSH_INTERVAL_SECS", default_value_t = 10)]
    pub push_interval_secs: u64,

    /// The current competition's ID — mandatory, and must equal whatever
    /// roc-server's own --competition-id/ROC_SERVER_COMPETITION_ID is set
    /// to. Sent with every punch pushed to roc-server (see pusher.rs);
    /// roc-server rejects a push whose competition_id doesn't match its own
    /// configured value, and only ever serves /mip and /roc punches tagged
    /// with the current one — this is what actually stops a previous
    /// event's punches from leaking into a new one that reuses the same
    /// roc-server (see roc-server's own Args::competition_id doc comment
    /// for the full rationale). Runtime-changeable without a restart via
    /// POST /setcompetitionid (web.rs) or lora-tui's /competitionid
    /// command — this value is only a *starting* point for whatever a
    /// technician sets at the start of an event, not fixed at boot like
    /// most of the other settings here.
    #[arg(long, env = "LORA_COMPETITION_ID")]
    pub competition_id: String,

    /// Initial expected node addresses ("10,11,12") — only used until a
    /// list is saved from the web page, which then wins (see settings.rs).
    #[arg(long, env = "LORA_EXPECTED_NODES", default_value = "")]
    pub expected_nodes: String,

    /// Initial test card number — only used until one is saved from the
    /// web page. Without one, test punches are refused.
    #[arg(long, env = "LORA_TEST_CARD_ID")]
    pub test_card_id: Option<u32>,

    /// The competition monitor's address, linked from the status page.
    #[arg(long, env = "LORA_DASHBOARD_URL")]
    pub dashboard_url: Option<String>,

    /// Seconds between BEACON broadcasts that let nodes see they reach this
    /// base station (shown on a node's display); 0 = no beacon.
    #[arg(long, env = "LORA_BEACON_INTERVAL", default_value_t = 60)]
    pub beacon_interval: u64,

    /// Where the esp32-node firmware build for OTA updates is published
    /// (esp32-node.bin + esp32-node.version, put there by deploy.py).
    #[arg(long, env = "LORA_FIRMWARE_DIR", default_value = "/var/lib/lora-server/firmware")]
    pub firmware_dir: String,
}
