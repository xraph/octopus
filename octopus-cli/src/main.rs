//! Octopus CLI

mod gen;

use anyhow::Result;
use clap::{Parser, Subcommand};
use octopus_config::{load_and_merge, load_config};
use octopus_runtime::{ServerBuilder, SignalHandler};
use opentelemetry_otlp::WithExportConfig;
use std::path::PathBuf;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser)]
#[command(name = "octopus")]
#[command(about = "Octopus API Gateway", long_about = None)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Serve the gateway (start the server)
    Serve {
        /// Config file(s) or directory. Multiple values are merged in order.
        /// If a directory is given, all *.yaml/*.yml/*.json/*.toml files are merged.
        #[arg(short, long, default_value = "config.yaml")]
        config: Vec<PathBuf>,

        /// Log level (trace, debug, info, warn, error). Overrides
        /// `observability.logging.level` from the config when set.
        #[arg(short, long)]
        log_level: Option<String>,
    },

    /// Validate configuration file(s)
    Validate {
        /// Config file(s) or directory
        #[arg(short, long, default_value = "config.yaml")]
        config: Vec<PathBuf>,
    },

    /// Generate config, schema, and TypeScript client from API specs
    Gen {
        /// Path to octopus-gen.yaml configuration file
        #[arg(short, long, default_value = "octopus-gen.yaml")]
        config: PathBuf,
    },

    /// Print the Octopus CRD definitions as YAML (pipe to `kubectl apply -f -`)
    Crd,

    /// Show version information
    Version,
}

#[tokio::main]
async fn main() -> Result<()> {
    // rustls 0.23 is compiled here with multiple crypto backends (aws-lc-rs from
    // the rustls default + ring via kube's `rustls-tls`), so the process-level
    // CryptoProvider is ambiguous. Install one explicitly before any TLS client
    // (e.g. the Kubernetes discovery client) is constructed — otherwise rustls
    // panics: "Could not automatically determine the process-level CryptoProvider".
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("install default rustls CryptoProvider");

    let cli = Cli::parse();

    match cli.command {
        Commands::Serve { config, log_level } => {
            // Load configuration first so logging can honor observability.logging
            // (level/format). The CLI --log-level still overrides the config level.
            let files = resolve_config_files(&config)?;
            let config = load_config_files(&files)?;
            let tracer_provider = init_tracing(log_level.as_deref(), Some(&config.observability))?;

            tracing::info!("Starting Octopus API Gateway");
            tracing::info!(
                listen = %config.gateway.listen,
                workers = config.gateway.workers,
                "Configuration loaded"
            );

            // Watch the files the config came from, so edits apply without a
            // restart. A directory is expanded once, here: files added to it
            // later need a restart to be picked up.
            let server = ServerBuilder::new()
                .config(config)
                .config_paths(files)
                .build()
                .await?;

            // Setup signal handler
            let shutdown_signal = server.shutdown_signal();
            tokio::spawn(async move {
                let handler = SignalHandler::new(shutdown_signal);
                handler.run().await;
            });

            // Run server
            tracing::info!("Server starting...");
            server.run().await?;

            // Flush any pending OTLP trace batches before exit. 0.32 removed
            // global::shutdown_tracer_provider(); the provider itself must be
            // shut down, so it is threaded back from init_tracing.
            if let Some(provider) = tracer_provider {
                if let Err(e) = provider.shutdown() {
                    tracing::warn!(error = %e, "OTLP trace provider shutdown failed");
                }
            }

            tracing::info!("Server stopped");
            Ok(())
        }

        Commands::Validate { config } => {
            tracing_subscriber::fmt().with_target(false).init();

            tracing::info!("Validating configuration");

            match load_config_paths(&config) {
                Ok(cfg) => {
                    tracing::info!("✓ Configuration is valid");
                    tracing::info!("  Listen: {}", cfg.gateway.listen);
                    tracing::info!("  Upstreams: {}", cfg.upstreams.len());
                    tracing::info!("  Routes: {}", cfg.routes.len());
                    tracing::info!("  Plugins: {}", cfg.plugins.len());
                    Ok(())
                }
                Err(e) => {
                    tracing::error!("✗ Configuration validation failed: {}", e);
                    std::process::exit(1);
                }
            }
        }

        Commands::Gen { config } => {
            let _ = init_tracing(Some("info"), None)?;

            tracing::info!("Running code generation");
            gen::run_gen(&config).await?;
            Ok(())
        }

        Commands::Crd => {
            let yaml = octopus_k8s::crd::all_crds_yaml()
                .map_err(|e| anyhow::anyhow!("failed to generate CRDs: {e}"))?;
            print!("{yaml}");
            Ok(())
        }

        Commands::Version => {
            println!("Octopus API Gateway");
            println!("Version: {}", env!("CARGO_PKG_VERSION"));
            println!("Rust version: {}", env!("CARGO_PKG_RUST_VERSION"));
            Ok(())
        }
    }
}

/// Load config from one or more paths, supporting directories
fn load_config_paths(paths: &[PathBuf]) -> octopus_core::Result<octopus_config::Config> {
    load_config_files(&resolve_config_files(paths)?)
}

/// The config files `paths` names, in merge order. A directory expands to its
/// `*.yaml`, `*.yml`, `*.json` and `*.toml` files: all of them by name when it
/// is the only path, else by extension in that order and by name within each.
/// No paths means `config.yaml`.
fn resolve_config_files(paths: &[PathBuf]) -> octopus_core::Result<Vec<PathBuf>> {
    if paths.is_empty() {
        return Ok(vec![PathBuf::from("config.yaml")]);
    }

    let mut files: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !path.is_dir() {
            files.push(path.clone());
            continue;
        }
        let mut dir_files: Vec<PathBuf> = Vec::new();
        for ext in &["yaml", "yml", "json", "toml"] {
            let glob_pattern = path.join(format!("*.{ext}"));
            if let Ok(entries) = glob::glob(&glob_pattern.to_string_lossy()) {
                let mut found: Vec<PathBuf> = entries.flatten().collect();
                found.sort();
                dir_files.extend(found);
            }
        }
        if paths.len() == 1 {
            dir_files.sort();
        }
        if dir_files.is_empty() && paths.len() == 1 {
            return Err(octopus_core::Error::Config(format!(
                "No config files found in directory: {}",
                path.display()
            )));
        }
        tracing::info!(dir = %path.display(), files = dir_files.len(), "Loading config from directory");
        files.extend(dir_files);
    }
    Ok(files)
}

/// Load one config file, or merge several in order.
fn load_config_files(files: &[PathBuf]) -> octopus_core::Result<octopus_config::Config> {
    if let [file] = files {
        return load_config(file, true);
    }
    tracing::info!(files = files.len(), "Merging config files");
    for f in files {
        tracing::info!("  Loading: {}", f.display());
    }
    load_and_merge(files.to_vec())
}

/// Log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogFormat {
    Text,
    Json,
}

/// Resolve the effective log level and output format.
///
/// Level precedence: explicit `--log-level` > `observability.logging.level` >
/// `info`. `RUST_LOG` still layers on top via the env filter. The format comes
/// from `observability.logging.format` (`json` → JSON lines, otherwise text).
fn resolve_logging(
    cli_level: Option<&str>,
    obs: Option<&octopus_config::types::ObservabilityConfig>,
) -> (tracing::Level, LogFormat) {
    let level_str = cli_level
        .or_else(|| obs.map(|o| o.logging.level.as_str()))
        .unwrap_or("info");
    let level = match level_str.to_lowercase().as_str() {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "info" => tracing::Level::INFO,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    };
    let format = match obs.map(|o| o.logging.format.to_lowercase()).as_deref() {
        Some("json") => LogFormat::Json,
        _ => LogFormat::Text,
    };
    (level, format)
}

/// The OTLP endpoint to export traces to, or `None` when tracing is disabled or
/// no endpoint is configured. The `jaeger_endpoint` field is treated as an OTLP
/// endpoint (e.g. `http://localhost:4317`).
fn trace_export_endpoint(
    obs: Option<&octopus_config::types::ObservabilityConfig>,
) -> Option<String> {
    let obs = obs?;
    if !obs.tracing.enabled {
        return None;
    }
    obs.tracing.jaeger_endpoint.clone()
}

fn init_tracing(
    cli_level: Option<&str>,
    obs: Option<&octopus_config::types::ObservabilityConfig>,
) -> Result<Option<opentelemetry_sdk::trace::SdkTracerProvider>> {
    let (level, format) = resolve_logging(cli_level, obs);

    let filter = tracing_subscriber::EnvFilter::from_default_env()
        .add_directive(level.into())
        // Suppress mdns-sd VPN errors - harmless library-level logs that occur
        // when attempting multicast on VPN tunnel interfaces (utun*).
        .add_directive("mdns_sd=warn".parse()?);

    // Optional OTLP trace exporter, enabled by `observability.tracing`.
    let (otel_layer, tracer_provider) = match trace_export_endpoint(obs) {
        Some(endpoint) => {
            let exporter = opentelemetry_otlp::SpanExporter::builder()
                .with_tonic()
                .with_endpoint(endpoint.clone())
                .build()
                .map_err(|e| anyhow::anyhow!("failed to build OTLP trace exporter: {e}"))?;

            let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
                .build();

            let tracer = opentelemetry::trace::TracerProvider::tracer(&provider, "octopus");
            opentelemetry::global::set_tracer_provider(provider.clone());

            tracing::info!(otlp_endpoint = %endpoint, "Distributed tracing enabled (OTLP)");
            (
                Some(tracing_opentelemetry::layer().with_tracer(tracer)),
                Some(provider),
            )
        }
        None => (None, None),
    };

    let registry = tracing_subscriber::registry().with(filter).with(otel_layer);
    match format {
        LogFormat::Json => registry
            .with(tracing_subscriber::fmt::layer().with_target(false).json())
            .init(),
        LogFormat::Text => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_target(false)
                    .with_level(true),
            )
            .init(),
    }

    Ok(tracer_provider)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octopus_config::types::{LoggingConfig, ObservabilityConfig};

    fn obs_with(level: &str, format: &str) -> ObservabilityConfig {
        ObservabilityConfig {
            logging: LoggingConfig {
                level: level.to_string(),
                format: format.to_string(),
            },
            ..Default::default()
        }
    }

    #[test]
    fn resolve_config_files_expands_directories_in_order() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b.yaml", "a.yml", "c.toml", "notes.txt"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let files = resolve_config_files(&[dir.path().to_path_buf()]).unwrap();
        let names: Vec<_> = files
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.yml", "b.yaml", "c.toml"]);

        let extra = PathBuf::from("override.yaml");
        let files = resolve_config_files(&[dir.path().to_path_buf(), extra.clone()]).unwrap();
        assert_eq!(files.len(), 4);
        assert_eq!(files.last(), Some(&extra));

        let empty = tempfile::tempdir().unwrap();
        assert!(resolve_config_files(&[empty.path().to_path_buf()]).is_err());
        assert_eq!(
            resolve_config_files(&[]).unwrap(),
            [PathBuf::from("config.yaml")]
        );
    }

    #[test]
    fn cli_level_overrides_config() {
        let obs = obs_with("info", "text");
        let (level, _) = resolve_logging(Some("debug"), Some(&obs));
        assert_eq!(level, tracing::Level::DEBUG);
    }

    #[test]
    fn config_level_used_when_no_cli() {
        let obs = obs_with("warn", "text");
        let (level, _) = resolve_logging(None, Some(&obs));
        assert_eq!(level, tracing::Level::WARN);
    }

    #[test]
    fn defaults_to_info_text() {
        let (level, format) = resolve_logging(None, None);
        assert_eq!(level, tracing::Level::INFO);
        assert_eq!(format, LogFormat::Text);
    }

    #[test]
    fn json_format_from_config() {
        let obs = obs_with("info", "json");
        let (_, format) = resolve_logging(None, Some(&obs));
        assert_eq!(format, LogFormat::Json);
    }

    #[test]
    fn trace_endpoint_none_when_disabled() {
        let mut obs = obs_with("info", "text");
        obs.tracing.enabled = false;
        obs.tracing.jaeger_endpoint = Some("http://localhost:4317".into());
        assert_eq!(trace_export_endpoint(Some(&obs)), None);
    }

    #[test]
    fn trace_endpoint_some_when_enabled_with_endpoint() {
        let mut obs = obs_with("info", "text");
        obs.tracing.enabled = true;
        obs.tracing.jaeger_endpoint = Some("http://localhost:4317".into());
        assert_eq!(
            trace_export_endpoint(Some(&obs)).as_deref(),
            Some("http://localhost:4317")
        );
    }

    #[test]
    fn trace_endpoint_none_when_enabled_without_endpoint() {
        let mut obs = obs_with("info", "text");
        obs.tracing.enabled = true;
        obs.tracing.jaeger_endpoint = None;
        assert_eq!(trace_export_endpoint(Some(&obs)), None);
    }
}
