use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    signal::unix::{Signal, SignalKind, signal},
    task,
    time::{sleep, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[cfg(feature = "full")]
use tokio::time::{MissedTickBehavior, interval};

use crate::store::Store;
use crate::{
    aof::{Aof, FsyncPolicy},
    resp::ParseError,
};
use crate::{
    command::{Command, CommandError, Protocol, Reply},
    metrics::Metrics,
};
mod aof;
mod command;
mod healthcheck;
mod limits;
mod logger;
mod metrics;
mod resp;
mod store;

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        if let Err(e) = healthcheck::healthz() {
            eprintln!("healthcheck failed: {e}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    logger::check_env()?;
    let bind_addr = env_or("BIND_ADDR", "0.0.0.0");
    let port = env_or("EXPOSE_PORT", "3131");
    let metrics_port = env_or("METRICS_PORT", "9131");
    #[cfg(feature = "full")]
    let purge_limit = env_positive_u64("PURGE_LIMIT", 1000)?;
    #[cfg(feature = "full")]
    let purge_int = env_positive_u64("PURGE_INTERVAL", 100)?;
    let aof_path = env_or("AOF_PATH", "/data/appendonly.aof");
    let policy = parse_fsync_policy(&env_or("AOF_FSYNC", "everysec"))?;
    let shutdown_timeout = Duration::from_secs(env_positive_u64("SHUTDOWN_TIMEOUT", 10)?);

    let max_clients = env_positive_u64("MAX_CLIENTS", 1000)?;
    let idle_timeout = env_duration("IDLE_TIMEOUT", 3600)?;
    let requirepass: Option<Arc<[u8]>> = std::env::var("REQUIREPASS")
        .ok()
        .filter(|p| !p.is_empty())
        .map(|p| Arc::from(p.into_bytes()));
    log_info!(
        "Authentication: {}",
        if requirepass.is_some() {
            "enabled"
        } else {
            "disabled"
        }
    );

    let sigint = signal(SignalKind::interrupt())?;
    let sigterm = signal(SignalKind::terminate())?;
    let cancellation_token = CancellationToken::new();
    tokio::spawn(shutdown_signal(sigint, sigterm, cancellation_token.clone()));

    let store = Store::new();
    let metrics = Arc::new(Metrics::new());
    let aof = Aof::open(&aof_path, policy)?;
    log_info!("AOF file: {}", aof_path);
    let replayed = Aof::replay(&aof_path, &store)?;
    log_info!("AOF replayed: {} commands", replayed);

    let addr = format!("{}:{}", bind_addr, port);
    let listener = TcpListener::bind(addr).await?;
    let bind_addr = listener.local_addr()?;
    log_info!("Listening on: {bind_addr}");

    aof.start_fsync_task();

    #[cfg(feature = "full")]
    let reaper_store = store.clone();
    #[cfg(feature = "full")]
    let reaper_token = cancellation_token.clone();
    #[cfg(feature = "full")]
    let reaper_metrics = metrics.clone();
    #[cfg(feature = "full")]
    task::spawn(async move {
        let mut purge_interval = interval(Duration::from_millis(purge_int));
        purge_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            if reaper_token.is_cancelled() {
                break;
            }
            let purged = reaper_store.purge_expired(purge_limit);
            if purged > 0 {
                log_debug!("{purged} expired data have been purged.");
                reaper_metrics.count_expired(purged);
            }
            if purged == purge_limit {
                task::yield_now().await;
                continue;
            }

            tokio::select! {
                _ = purge_interval.tick() => {},
                _ = reaper_token.cancelled() => break,
            }
        }
    });

    let metrics_addr = format!("{}:{}", bind_addr.ip(), metrics_port);
    let metrics_listener = TcpListener::bind(metrics_addr).await?;
    let metrics_store = store.clone();
    let metrics_token = cancellation_token.clone();
    let metrics_metrics = metrics.clone();
    task::spawn(async move {
        loop {
            tokio::select! {
                _ = metrics_token.cancelled() => {
                    drop(metrics_listener);
                    break
                },
                res = metrics_listener.accept() => {
                    let (socket, _) = match res {
                        Ok(conn) => conn,
                        Err(e) => {
                            log_warn!("Failed to accept metrics connection: {:?}", e);
                            continue;
                        }
                    };
                    tokio::spawn(serve_metrics(
                        socket,
                        metrics_metrics.clone(),
                        metrics_store.clone(),
                        aof_path.clone(),
                    ));
                },
            }
        }
    });

    let tracker = TaskTracker::new();
    let listener_token = cancellation_token.clone();
    loop {
        tokio::select! {
            _ = listener_token.cancelled() => {
                drop(listener);
                break
            },
            res = listener.accept() => {
                let (socket, peer_addr) = res?;
                let store = store.clone();

                if tracker.len() as u64 >= max_clients {
                    log_warn!("max number of clients reached");
                    let _ = socket.try_write(b"-ERR max number of clients reached\r\n");
                    drop(socket);
                    continue;
                }
                if let Err(e) = socket.set_nodelay(true) {
                    log_warn!("Failed to set TCP_NODELAY for {}: {:?}", peer_addr, e);
                }

                let aof = aof.clone();
                let client_token = cancellation_token.clone();
                let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
                let requirepass = requirepass.clone();
                let metrics = metrics.clone();
                tracker.spawn(async move {
                    let ctx = ClientContext {
                        store: &store,
                        aof: &aof,
                        cancellation_token: &client_token,
                        idle_timeout,
                        client_id,
                        requirepass: requirepass.as_deref(),
                        metrics: &metrics,
                    };
                    if let Err(e) = handle_client(socket, peer_addr, ctx).await {
                        log_err!("Error handling client {}: {:?}", peer_addr, e);
                    }
                });
            }
        }
    }

    tracker.close();

    if timeout(shutdown_timeout, tracker.wait()).await.is_err() {
        log_warn!(
            "Shutdown timed out after {:?} with {} client connection(s) still open, exiting anyway",
            shutdown_timeout,
            tracker.len()
        );
    }
    aof.fsync_before_shutdown()?;

    Ok(())
}

const METRICS_REQUEST_LIMIT: usize = 8 * 1024;
const METRICS_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

enum MetricsRequest {
    Complete(Vec<u8>),
    TooLarge,
}

async fn read_metrics_request(socket: &mut TcpStream) -> std::io::Result<Option<MetricsRequest>> {
    let mut buf = Vec::with_capacity(1024);
    loop {
        if socket.read_buf(&mut buf).await? == 0 {
            return Ok(None);
        }
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Ok(Some(MetricsRequest::Complete(buf)));
        }
        if buf.len() > METRICS_REQUEST_LIMIT {
            return Ok(Some(MetricsRequest::TooLarge));
        }
    }
}

async fn serve_metrics(
    mut socket: TcpStream,
    metrics: Arc<Metrics>,
    store: Store,
    aof_path: String,
) {
    let request = match timeout(METRICS_REQUEST_TIMEOUT, read_metrics_request(&mut socket)).await {
        Ok(Ok(Some(request))) => request,
        Ok(Ok(None)) => {
            log_debug!("Metrics connection closed before a complete request");
            return;
        }
        Ok(Err(e)) => {
            log_warn!("Failed to read HTTP request: {:?}", e);
            return;
        }
        Err(_) => {
            log_debug!("Metrics request timed out");
            return;
        }
    };

    let response = match request {
        MetricsRequest::Complete(buf) if buf.starts_with(b"GET /metrics ") => {
            let aof_file_len = std::fs::metadata(&aof_path).map(|m| m.len()).unwrap_or(0);
            let body = metrics.render(store.dbsize(), aof_file_len);
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        }
        MetricsRequest::Complete(_) => {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        }
        MetricsRequest::TooLarge => {
            "HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        }
    };
    if let Err(e) = socket.write_all(response.as_bytes()).await {
        log_warn!("Failed to write metrics response: {:?}", e);
    }
}

async fn shutdown_signal(mut sigint: Signal, mut sigterm: Signal, token: CancellationToken) {
    tokio::select! {
        _ = sigint.recv() => {
            log_info!("Received SIGINT (Ctrl+C), starting shutdown...");
        }
        _ = sigterm.recv() => {
            log_info!("Received SIGTERM (Termination), starting shutdown...");
        }
    }
    token.cancel();
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn env_positive_u64(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Err(_) => Ok(default),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(format!("{name} must be a positive integer")),
        },
    }
}

fn env_duration(name: &str, default: u64) -> Result<Option<Duration>, String> {
    match std::env::var(name) {
        Err(_) => Ok(Some(Duration::from_secs(default))),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) => {
                if n == 0 {
                    Ok(None)
                } else {
                    Ok(Some(Duration::from_secs(n)))
                }
            }
            _ => Err(format!("{name} must be a non-negative integer")),
        },
    }
}

fn parse_fsync_policy(value: &str) -> Result<FsyncPolicy, String> {
    match value.to_ascii_lowercase().as_str() {
        "always" => Ok(FsyncPolicy::Always),
        "everysec" => Ok(FsyncPolicy::EverySec),
        "no" => Ok(FsyncPolicy::No),
        _ => Err("AOF_FSYNC must be always, everysec or no".to_string()),
    }
}

fn check_auth(
    requirepass: Option<&[u8]>,
    username: Option<&[u8]>,
    password: &[u8],
) -> Result<(), CommandError> {
    match requirepass {
        Some(p) => {
            if matches!(username, None | Some(b"default")) {
                if password.len() != p.len() {
                    return Err(CommandError::WrongPass);
                }

                if password
                    .iter()
                    .zip(p.iter())
                    .fold(0, |xor, (p_byte, rp_byte)| xor | p_byte ^ rp_byte)
                    == 0
                {
                    Ok(())
                } else {
                    Err(CommandError::WrongPass)
                }
            } else {
                Err(CommandError::WrongPass)
            }
        }
        None => match username {
            Some(u) => match u {
                b"default" => Ok(()),
                _ => Err(CommandError::WrongPass),
            },
            None => Err(CommandError::AuthNotConfigured),
        },
    }
}

fn dispatch(
    args: &[Vec<u8>],
    protocol: &mut Protocol,
    authenticated: &mut bool,
    ctx: &ClientContext<'_>,
) -> Reply {
    let parsed = Command::from_args(args);

    if !*authenticated {
        let exempt = args
            .first()
            .is_some_and(|n| n.eq_ignore_ascii_case(b"AUTH") || n.eq_ignore_ascii_case(b"HELLO"))
            || matches!(
                parsed,
                Err(CommandError::UnknownCommand { .. } | CommandError::WrongArity(_))
            );
        if !exempt {
            return Reply::from(CommandError::NoAuth);
        }
    }

    let cmd = match parsed {
        Ok(cmd) => {
            ctx.metrics.count_command(&cmd);
            cmd
        }
        Err(e) => return Reply::from(e),
    };

    if let Command::Info { section } = &cmd {
        return Reply::Bulk(Command::info_text(section.as_deref(), ctx.metrics));
    }

    if let Command::Auth { username, password } = &cmd {
        match check_auth(ctx.requirepass, username.as_deref(), password) {
            Ok(_) => {
                *authenticated = true;
                return Reply::Simple("OK");
            }
            Err(e) => return Reply::from(e),
        }
    }

    #[cfg(feature = "full")]
    if matches!(cmd, Command::Rewriteaof) {
        return match ctx.aof.rewrite(ctx.store) {
            Ok(()) => {
                log_info!("AOF rewritten");
                Reply::Simple("OK")
            }
            Err(e) => {
                log_err!("AOF rewrite failed: {}", e);
                Reply::Error(format!("ERR AOF rewrite failed: {e}"))
            }
        };
    }
    if let Command::Hello { protover, auth } = cmd {
        if let Some((username, password)) = auth {
            match check_auth(ctx.requirepass, Some(&username), &password) {
                Ok(_) => *authenticated = true,
                Err(e) => return Reply::from(e),
            }
        }
        if !*authenticated {
            return Reply::from(CommandError::HelloNoAuth);
        }

        if let Some(p) = protover {
            *protocol = p;
        }
        let proto = match *protocol {
            Protocol::Resp2 => 2,
            Protocol::Resp3 => 3,
        };

        return Reply::Map(vec![
            (
                Reply::Bulk(b"server".to_vec()),
                Reply::Bulk(b"minidis".to_vec()),
            ),
            (
                Reply::Bulk(b"version".to_vec()),
                Reply::Bulk(env!("CARGO_PKG_VERSION").into()),
            ),
            (Reply::Bulk(b"proto".to_vec()), Reply::Integer(proto)),
            (
                Reply::Bulk(b"id".to_vec()),
                Reply::Integer(ctx.client_id as i64),
            ),
            (
                Reply::Bulk(b"mode".to_vec()),
                Reply::Bulk(b"standalone".to_vec()),
            ),
            (
                Reply::Bulk(b"role".to_vec()),
                Reply::Bulk(b"master".to_vec()),
            ),
            (Reply::Bulk(b"modules".to_vec()), Reply::Array(Vec::new())),
        ]);
    }
    if cmd.is_write() {
        ctx.aof.run_write(cmd, args, ctx.store)
    } else {
        cmd.execute(ctx.store)
    }
}

struct ClientContext<'a> {
    store: &'a Store,
    aof: &'a Aof,
    cancellation_token: &'a CancellationToken,
    idle_timeout: Option<Duration>,
    client_id: u64,
    requirepass: Option<&'a [u8]>,
    metrics: &'a Metrics,
}

struct ClientGuard<'a> {
    metrics: &'a Metrics,
}
impl Drop for ClientGuard<'_> {
    fn drop(&mut self) {
        self.metrics.client_disconnected();
    }
}

async fn handle_client(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    ctx: ClientContext<'_>,
) -> tokio::io::Result<()> {
    ctx.metrics.client_connected();
    let _guard = ClientGuard {
        metrics: ctx.metrics,
    };

    let mut out: Vec<u8> = Vec::new();
    let mut buffer: Vec<u8> = Vec::with_capacity(4096);
    let mut protocol = Protocol::Resp2;
    let mut authenticated = ctx.requirepass.is_none();
    let mut seen_data = false;
    loop {
        let bytes_read = tokio::select! {
            res = stream.read_buf(&mut buffer) => res?,
            _ = ctx.cancellation_token.cancelled() => return Ok(()),
            _ = sleep(ctx.idle_timeout.unwrap_or_default()), if ctx.idle_timeout.is_some() => {
                log_debug!("Idle timeout: {}", peer_addr);
                return Ok(());
            },
        };

        if bytes_read == 0 {
            if seen_data {
                log_debug!("Client disconnected: {}", peer_addr);
            } else {
                log_debug!("Connection closed without data: {}", peer_addr);
            }
            return Ok(());
        }

        if !seen_data {
            seen_data = true;
            log_debug!("New client connected: {}", peer_addr);
        }

        loop {
            let parse_res = if buffer.first() == Some(&b'*') {
                resp::parse_command(&buffer)
            } else {
                resp::parse_inline_command(&buffer)
            };

            match parse_res {
                Ok(Some((args, consumed))) => {
                    buffer.drain(..consumed);
                    if args.is_empty() {
                        continue;
                    }
                    let cmd_result = dispatch(&args, &mut protocol, &mut authenticated, &ctx);
                    if let Reply::Error(msg) = &cmd_result {
                        ctx.metrics.count_error(msg.split(' ').next().unwrap());
                    }
                    cmd_result.encode(&mut out, &protocol)
                }
                Ok(None) => break,
                Err(e) => {
                    log_err!("Protocol error: {:?}", e);
                    ctx.metrics.count_error("ERR");
                    match e {
                        ParseError::UnbalancedQuotes => {
                            out.extend_from_slice(
                                b"-ERR Protocol error: unbalanced quotes in request\r\n",
                            );
                        }
                        ParseError::InlineLineTooLong => {
                            out.extend_from_slice(
                                b"-ERR Protocol error: too big inline request\r\n",
                            );
                        }
                        _ => {
                            out.extend_from_slice(b"-ERR Protocol error\r\n");
                        }
                    }
                    stream.write_all(&out).await?;
                    return Ok(());
                }
            }
        }

        if !out.is_empty() {
            stream.write_all(&out).await?;
            out.clear();
        }

        if buffer.len() > limits::MAX_BUFFER_SIZE {
            ctx.metrics.count_error("ERR");
            stream
                .write_all(b"-ERR Protocol error: request too large\r\n")
                .await?;
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_auth_with_a_password_configured() {
        let pass = Some(&b"s3cret"[..]);
        assert!(check_auth(pass, None, b"s3cret").is_ok());
        assert!(check_auth(pass, Some(b"default"), b"s3cret").is_ok());
        for (username, password) in [
            (None, &b"wrong"[..]),
            (None, b"s3cre"),
            (None, b"s3cret!"),
            (None, b""),
            (Some(&b"default"[..]), b"wrong"),
            (Some(b"other"), b"s3cret"),
        ] {
            assert!(matches!(
                check_auth(pass, username, password),
                Err(CommandError::WrongPass)
            ));
        }
    }

    #[test]
    fn check_auth_without_a_password_configured() {
        assert!(matches!(
            check_auth(None, None, b"anything"),
            Err(CommandError::AuthNotConfigured)
        ));
        assert!(check_auth(None, Some(b"default"), b"anything").is_ok());
        assert!(matches!(
            check_auth(None, Some(b"other"), b"anything"),
            Err(CommandError::WrongPass)
        ));
    }
}
