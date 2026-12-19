use agy_gateway::{auth, harness, lifecycle, log, models, net, request, server, upstream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const HELP: &str = "agy-gateway — Antigravity (agy) models over Anthropic / OpenAI APIs

USAGE:
    agy-gateway [serve] [OPTIONS]
    agy-gateway export-token [--out PATH] [--keychain-service NAME]   (macOS)
    agy-gateway check-token  [token options]

ENDPOINTS (default http://127.0.0.1:8793):
    POST /v1/messages, /v1/messages/count_tokens   Anthropic Messages
    POST /v1/chat/completions                      OpenAI Chat Completions
    POST /v1/responses                             OpenAI Responses
    GET  /v1/models, /health

OPTIONS:
    --host HOST                 bind address            [env AGY_GATEWAY_HOST, default 127.0.0.1]
    --port PORT                 bind port               [env AGY_GATEWAY_PORT, default 8793]
    --default-model SLUG        fallback for unknown model names [default gemini-4-hydrogen-medium]
    --model-map JSON|PATH       e.g. '{\"claude-sonnet-4-5\":\"claude-sonnet-5-5-medium\"}'
    --token-file PATH           token JSON (access_token/refresh_token) [env AGY_GATEWAY_TOKEN_FILE]
                                default: macOS keychain; elsewhere ~/.config/agy-gateway/token.json
    --keychain-service NAME     macOS keychain service  [default gemini]
    --oauth-client PATH         JSON with client_id/client_secret for refreshing
                                (or env AGY_OAUTH_CLIENT_ID / AGY_OAUTH_CLIENT_SECRET,
                                 or ~/.config/agy-gateway/oauth_client.json)
    --timeout SECS              upstream read timeout   [default 600]
    --retries N                 retries on 5xx/connection errors [default 2]
    --no-strip-harness-identity send harness system prompts verbatim in systemInstruction
    --system-prefix TEXT        neutral systemInstruction kept after relocation (\"\" = none)
    --upstream URL              override upstream (testing), e.g. http://127.0.0.1:9999
    --dump-dir DIR              debug: write upstream request bodies (prompts, never tokens)
    --log-file PATH             also append logs here   [env AGY_GATEWAY_LOG]
    --debug                     verbose logging
    -V, --version | -h, --help
";

struct Args {
    cmd: String,
    host: String,
    port: u16,
    default_model: String,
    model_map: Option<String>,
    token_file: Option<PathBuf>,
    keychain_service: String,
    oauth_client: Option<PathBuf>,
    timeout: u64,
    retries: u32,
    strip: bool,
    system_prefix: Option<String>,
    upstream: Option<String>,
    dump_dir: Option<String>,
    log_file: Option<String>,
    debug: bool,
    out: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let mut a = Args {
        cmd: "serve".into(),
        host: env("AGY_GATEWAY_HOST").unwrap_or_else(|| "127.0.0.1".into()),
        port: env("AGY_GATEWAY_PORT").and_then(|p| p.parse().ok()).unwrap_or(8793),
        default_model: env("AGY_GATEWAY_DEFAULT_MODEL").unwrap_or_else(|| models::DEFAULT_MODEL.into()),
        model_map: env("AGY_GATEWAY_MODEL_MAP"),
        token_file: env("AGY_GATEWAY_TOKEN_FILE").map(PathBuf::from),
        keychain_service: "gemini".into(),
        oauth_client: env("AGY_OAUTH_CLIENT_FILE").map(PathBuf::from),
        timeout: 600,
        retries: 2,
        strip: true,
        system_prefix: Some(harness::DEFAULT_SYSTEM_PREFIX.into()),
        upstream: None,
        dump_dir: env("AGY_GATEWAY_DUMP_DIR"),
        log_file: env("AGY_GATEWAY_LOG"),
        debug: false,
        out: None,
    };
    let mut it = std::env::args().skip(1).peekable();
    if let Some(first) = it.peek() {
        if !first.starts_with('-') {
            a.cmd = it.next().unwrap();
        }
    }
    while let Some(arg) = it.next() {
        let (key, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut val = |name: &str| -> Result<String, String> {
            inline.clone().or_else(|| it.next()).ok_or_else(|| format!("{name} needs a value"))
        };
        match key.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("agy-gateway {}", server::VERSION);
                std::process::exit(0);
            }
            "--host" => a.host = val("--host")?,
            "--port" => a.port = val("--port")?.parse().map_err(|_| "--port must be a number")?,
            "--default-model" => a.default_model = val("--default-model")?,
            "--model-map" => a.model_map = Some(val("--model-map")?),
            "--token-file" => a.token_file = Some(PathBuf::from(val("--token-file")?)),
            "--keychain-service" => a.keychain_service = val("--keychain-service")?,
            "--oauth-client" => a.oauth_client = Some(PathBuf::from(val("--oauth-client")?)),
            "--timeout" => a.timeout = val("--timeout")?.parse().map_err(|_| "--timeout must be a number")?,
            "--retries" => a.retries = val("--retries")?.parse().map_err(|_| "--retries must be a number")?,
            "--strip-harness-identity" => a.strip = true,
            "--no-strip-harness-identity" => a.strip = false,
            "--system-prefix" => a.system_prefix = Some(val("--system-prefix")?),
            "--upstream" => a.upstream = Some(val("--upstream")?),
            "--dump-dir" => a.dump_dir = Some(val("--dump-dir")?),
            "--log-file" => a.log_file = Some(val("--log-file")?),
            "--debug" => a.debug = true,
            "--out" => a.out = Some(PathBuf::from(val("--out")?)),
            other => return Err(format!("unknown option: {other} (see --help)")),
        }
    }
    Ok(a)
}

fn token_source(a: &Args) -> auth::Source {
    if let Some(p) = &a.token_file {
        return auth::Source::File(p.clone());
    }
    if cfg!(target_os = "macos") {
        auth::Source::Keychain { service: a.keychain_service.clone() }
    } else {
        auth::Source::File(auth::default_token_file())
    }
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("agy-gateway: {e}");
            std::process::exit(2);
        }
    };
    log::init(args.log_file.as_deref(), args.debug);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let code = rt.block_on(run(args));
    std::process::exit(code);
}

async fn run(args: Args) -> i32 {
    match args.cmd.as_str() {
        "export-token" => {
            let out = args.out.clone().unwrap_or_else(auth::default_token_file);
            match auth::export_token(&args.keychain_service, &out) {
                Ok(()) => {
                    println!("wrote {} (mode 0600). Copy it to the Linux host as ~/.config/agy-gateway/token.json", out.display());
                    0
                }
                Err(e) => {
                    eprintln!("export-token failed: {e}");
                    1
                }
            }
        }
        "check-token" => {
            let store = auth::TokenStore::new(token_source(&args), args.oauth_client.clone());
            println!("source: {}", store.describe());
            match store.get(false).await {
                Ok(t) => {
                    println!("token ok (email={:?}, expires_in={:?}s, refreshable={})", t.email,
                        t.seconds_left().map(|s| s as i64), store.can_refresh().await);
                    0
                }
                Err(e) => {
                    eprintln!("token error: {e}");
                    1
                }
            }
        }
        "serve" => serve(args).await,
        other => {
            eprintln!("unknown command: {other} (see --help)");
            2
        }
    }
}

async fn serve(args: Args) -> i32 {
    let resolver = match models::Resolver::from_arg(args.default_model.clone(), args.model_map.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("invalid --model-map: {e}");
            return 2;
        }
    };
    let tokens = Arc::new(auth::TokenStore::new(token_source(&args), args.oauth_client.clone()));
    let mut cfg = upstream::Config {
        timeout: Duration::from_secs(args.timeout),
        retries: args.retries,
        dump_dir: args.dump_dir.clone(),
        strip_identity: args.strip,
        system_prefix: args.system_prefix.clone().filter(|p| !p.is_empty()),
        ..Default::default()
    };
    if let Some(u) = &args.upstream {
        cfg.target = net::Target::parse(u);
    }
    let up = upstream::Upstream {
        cfg,
        tokens: tokens.clone(),
        sigs: Arc::new(request::SigCache::new(20000)),
        convs: Arc::new(request::ConvStore::new(20000)),
        lifecycle: Arc::new(lifecycle::Lifecycle::new()),
    };
    match tokens.get(false).await {
        Ok(t) => log::info(&format!(
            "token loaded from {} for {} (expires in {}s)",
            tokens.describe(),
            t.email.as_deref().unwrap_or("?"),
            t.seconds_left().map(|s| s as i64).unwrap_or(-1)
        )),
        Err(e) => log::warn(&format!("starting without a usable token ({}): {e}", tokens.describe())),
    }
    let addr = format!("{}:{}", args.host, args.port);
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {addr}: {e}");
            return 1;
        }
    };
    log::info(&format!("agy-gateway {} listening on http://{addr} (default model {})", server::VERSION, resolver.default));
    let app = Arc::new(server::App { upstream: up, resolver });
    agy_gateway::catalog::check(&app.upstream);
    tokio::select! {
        _ = server::serve(listener, app) => {}
        _ = tokio::signal::ctrl_c() => { log::info("shutting down"); }
    }
    0
}
