//! Command-line entrypoint for the Rust port of `pkg`.

// DECISION: no custom global allocator. mimalloc trimmed walker CPU slightly
// but made Brotli payload compression ~25% slower (the brotli crate allocates
// large zeroed tables per stripe, which glibc serves from fresh zero pages),
// and it adds a C build dependency to every npm target.

use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn main() -> anyhow::Result<()> {
    // DECISION: a current-thread runtime is enough. `exec` only awaits
    // `spawn_blocking` joins of dedicated OS threads (which run on Tokio's
    // blocking pool regardless of flavor), and reqwest's blocking client runs
    // its own runtime. Skipping the multi-thread scheduler avoids spawning one
    // idle worker per core at startup and keeps it out of the binary.
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    if let Err(error) = runtime.block_on(run()) {
        // DECISION: the JS CLI writes fatal packaging errors to stdout with this
        // marker, and the oracle tests assert that channel and wording.
        println!("> Error! {error}");
        std::process::exit(2);
    }

    Ok(())
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(LevelFilter::TRACE)
        .finish()
        .with(rust_log_filter(
            &std::env::var("RUST_LOG").unwrap_or_default(),
        ))
        .try_init()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;

    if let Some(chdir) = std::env::var_os("CHDIR") {
        let current_dir = std::env::current_dir()?;
        if chdir != current_dir.as_os_str() {
            std::env::set_current_dir(chdir)?;
        }
    }

    pkg_rust::exec(std::env::args_os().skip(1)).await?;
    Ok(())
}

/// Builds the diagnostic log filter from `RUST_LOG`.
///
/// DECISION: this mirrors `EnvFilter::from_default_env()` for the
/// `target=level` / `level` / `target` directives (same parser, same
/// prefix matching, invalid directives reported and skipped, ERROR when no
/// directive is valid) without the `env-filter` feature, whose span/field
/// matching drags a regex DFA compiler into the binary for a debug-only knob.
fn rust_log_filter(value: &str) -> Targets {
    let mut valid = Vec::new();
    for directive in value.split(',').filter(|directive| !directive.is_empty()) {
        match directive.parse::<Targets>() {
            Ok(_) => valid.push(directive),
            Err(error) => eprintln!("ignoring `{directive}`: {error}"),
        }
    }
    if valid.is_empty() {
        return Targets::new().with_default(LevelFilter::ERROR);
    }
    valid
        .join(",")
        .parse()
        .unwrap_or_else(|_| Targets::new().with_default(LevelFilter::ERROR))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_log_filter_defaults_to_error_like_env_filter() {
        assert_eq!(
            rust_log_filter("").default_level(),
            Some(LevelFilter::ERROR)
        );
        assert_eq!(
            rust_log_filter(",,").default_level(),
            Some(LevelFilter::ERROR)
        );
        // Only invalid directives: EnvFilter falls back to ERROR too.
        assert_eq!(
            rust_log_filter("a=b=c").default_level(),
            Some(LevelFilter::ERROR)
        );
    }

    #[test]
    fn rust_log_filter_keeps_valid_directives_and_skips_invalid_ones() {
        let filter = rust_log_filter("info,hyper=debug,x=y=z,swc_ecma_parser");
        assert_eq!(filter.default_level(), Some(LevelFilter::INFO));
        let targets: Vec<_> = filter.iter().collect();
        assert!(targets.contains(&("hyper", LevelFilter::DEBUG)));
        assert!(targets.contains(&("swc_ecma_parser", LevelFilter::TRACE)));
        assert_eq!(targets.len(), 2);
        assert_eq!(
            rust_log_filter("off").default_level(),
            Some(LevelFilter::OFF)
        );
    }
}
