//! One-off byte-exactness check (not part of the bot).
//!
//! Loads the facts from `$LEXIS_HOME/facts.json` through the Rust port,
//! re-writes both state files via `flush()`, so the caller can `cmp` the
//! results against the files the TS bot wrote.

use lexis_core::config::LlmConfig;
use lexis_core::llm::LlmClient;
use lexis_core::logger::Logger;
use lexis_core::memory_long_term::LongTermMemory;

fn main() {
    let logger = Logger::new();
    let llm = LlmClient::new(
        LlmConfig {
            base_url: "http://localhost".into(),
            api_key: "k".into(),
            model: "m".into(),
            temperature: 0.7,
            max_tokens: 100.0,
            timeout: 1000.0,
        },
        logger.clone(),
    );
    let mem = LongTermMemory::new(llm, &logger);
    let rendered = mem.render_markdown();
    let on_disk = std::fs::read_to_string(lexis_core::paths::memory_md_path()).unwrap();
    println!("render == on-disk MEMORY.md: {}", rendered == on_disk);
    mem.flush();
    println!("long-term flushed");

    let config = lexis_core::config::load_config();
    let stm = lexis_core::memory_short_term::ShortTermMemory::new(&config.bot, &logger);
    stm.flush();
    println!("short-term flushed");
}
