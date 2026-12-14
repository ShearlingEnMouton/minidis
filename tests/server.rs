use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicU16, AtomicUsize, Ordering},
    thread::sleep,
    time::{Duration, Instant},
};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
static PORT: AtomicU16 = AtomicU16::new(20000);
static METRICS_PORT: AtomicU16 = AtomicU16::new(30000);

const SET_A: &[u8] = b"*3\r\n$3\r\nSET\r\n$1\r\na\r\n$1\r\n1\r\n";
const PASSWORD: &str = "s3cret";
const NOAUTH: &str = "-NOAUTH Authentication required.\r\n";
const WRONGPASS: &str = "-WRONGPASS invalid username-password pair or user is disabled.\r\n";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> TempDir {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("minidis-it-{}-{}", std::process::id(), id));
        fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }

    fn aof(&self) -> PathBuf {
        self.path.join("appendonly.aof")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Server {
    child: Child,
    port: u16,
    metrics_port: u16,
}

impl Server {
    fn start(aof: &PathBuf) -> Server {
        Server::start_with(aof, "always")
    }

    fn start_with(aof: &PathBuf, fsync: &str) -> Server {
        let mut server = Server::spawn(aof, fsync);
        server.wait_until_ready();
        server
    }

    fn start_with_password(aof: &PathBuf, password: &str) -> Server {
        let mut server = Server::spawn_with_env(aof, "always", &[("REQUIREPASS", password)]);
        server.wait_until_ready();
        server
    }

    fn spawn(aof: &PathBuf, fsync: &str) -> Server {
        Server::spawn_with_env(aof, fsync, &[])
    }

    fn spawn_with_env(aof: &PathBuf, fsync: &str, extra: &[(&str, &str)]) -> Server {
        Server::spawn_with_stdout(aof, fsync, extra, Stdio::null())
    }

    fn spawn_with_stdout(
        aof: &PathBuf,
        fsync: &str,
        extra: &[(&str, &str)],
        stdout: Stdio,
    ) -> Server {
        let port = PORT.fetch_add(1, Ordering::SeqCst);
        let metrics_port = METRICS_PORT.fetch_add(1, Ordering::SeqCst);
        let child = Command::new(env!("CARGO_BIN_EXE_minidis"))
            .env("BIND_ADDR", "127.0.0.1")
            .env("EXPOSE_PORT", port.to_string())
            .env("METRICS_PORT", metrics_port.to_string())
            .env("AOF_PATH", aof)
            .env("AOF_FSYNC", fsync)
            .env("LOG_LEVEL", "ERR")
            .envs(extra.iter().copied())
            .stdout(stdout)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Server {
            child,
            port,
            metrics_port,
        }
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(None) => {
                    if TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                        return;
                    }
                }
                Ok(Some(status)) => {
                    panic!("server exited before listening: {status}");
                }
                Err(e) => panic!("couldn't check the server: {e}"),
            }
            sleep(Duration::from_millis(50));
        }
        panic!("server did not start listening");
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
    }

    fn metrics_connect(&self) -> TcpStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match TcpStream::connect(("127.0.0.1", self.metrics_port)) {
                Ok(stream) => break stream,
                Err(e) => {
                    assert!(Instant::now() < deadline, "metrics port not open: {e}");
                    sleep(Duration::from_millis(50));
                }
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
    }

    fn http_get(&self, path: &str) -> String {
        let mut stream = self.metrics_connect();
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    fn stop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = Command::new("kill")
                .arg("-TERM")
                .arg(self.child.id().to_string())
                .status();
            let deadline = Instant::now() + Duration::from_secs(5);
            while let Ok(None) = self.child.try_wait() {
                if Instant::now() >= deadline {
                    break;
                }
                sleep(Duration::from_millis(20));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .unwrap();
        assert!(status.success(), "kill -{name} failed");
    }

    fn wait_for_exit(&mut self, limit: Duration) -> ExitStatus {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "server kept running");
            sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

fn send(stream: &mut TcpStream, parts: &[&str]) -> String {
    let mut buf = format!("*{}\r\n", parts.len());
    for part in parts {
        buf.push_str(&format!("${}\r\n{}\r\n", part.len(), part));
    }
    stream.write_all(buf.as_bytes()).unwrap();
    let mut reply = vec![0u8; 4096];
    let n = stream.read(&mut reply).unwrap();
    String::from_utf8(reply[..n].to_vec()).unwrap()
}

fn send_raw(stream: &mut TcpStream, bytes: &[u8], reply_len: usize) -> String {
    stream.write_all(bytes).unwrap();
    let mut reply = Vec::new();
    let mut chunk = [0u8; 4096];
    while reply.len() < reply_len {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "connection closed after {} bytes", reply.len());
        reply.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8(reply).unwrap()
}

#[cfg(feature = "full")]
fn integer(reply: &str) -> i64 {
    reply
        .strip_prefix(':')
        .and_then(|r| r.strip_suffix("\r\n"))
        .unwrap_or_else(|| panic!("not an integer reply: {reply:?}"))
        .parse()
        .unwrap()
}

#[cfg(feature = "full")]
#[test]
fn data_survives_a_restart() {
    let dir = TempDir::new();
    let mut server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["SET", "a", "1"]), "+OK\r\n");
    assert_eq!(send(&mut c, &["RPUSH", "l", "x", "y"]), ":2\r\n");
    assert_eq!(send(&mut c, &["HSET", "h", "f", "v"]), ":1\r\n");
    assert_eq!(send(&mut c, &["SET", "t", "v", "EX", "100"]), "+OK\r\n");
    drop(c);
    server.stop();

    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["GET", "a"]), "$1\r\n1\r\n");
    assert_eq!(
        send(&mut c, &["LRANGE", "l", "0", "-1"]),
        "*2\r\n$1\r\nx\r\n$1\r\ny\r\n"
    );
    assert_eq!(send(&mut c, &["HGET", "h", "f"]), "$1\r\nv\r\n");
    assert_eq!(send(&mut c, &["DBSIZE"]), ":4\r\n");
    let ttl = integer(&send(&mut c, &["TTL", "t"]));
    assert!((90..=100).contains(&ttl), "ttl was {ttl}");
}

#[cfg(feature = "full")]
#[test]
fn expired_key_is_not_restored() {
    let dir = TempDir::new();
    let mut server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["SET", "k", "v", "PX", "200"]), "+OK\r\n");
    assert_eq!(send(&mut c, &["SET", "keep", "v"]), "+OK\r\n");
    sleep(Duration::from_millis(500));
    drop(c);
    server.stop();

    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["GET", "k"]), "$-1\r\n");
    assert_eq!(send(&mut c, &["DBSIZE"]), ":1\r\n");
}

#[cfg(feature = "full")]
#[test]
fn rewriteaof_shrinks_the_file_and_keeps_the_data() {
    let dir = TempDir::new();
    let mut server = Server::start(&dir.aof());
    let mut c = server.connect();
    for i in 0..50 {
        assert_eq!(send(&mut c, &["SET", "a", &i.to_string()]), "+OK\r\n");
    }
    let before = fs::metadata(dir.aof()).unwrap().len();

    assert_eq!(send(&mut c, &["REWRITEAOF"]), "+OK\r\n");

    let after = fs::metadata(dir.aof()).unwrap().len();
    assert!(after < before, "{after} >= {before}");
    assert_eq!(send(&mut c, &["SET", "b", "after"]), "+OK\r\n");
    drop(c);
    server.stop();

    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["GET", "a"]), "$2\r\n49\r\n");
    assert_eq!(send(&mut c, &["GET", "b"]), "$5\r\nafter\r\n");
}

#[test]
fn an_incomplete_tail_is_truncated_on_start() {
    let dir = TempDir::new();
    let partial = b"*3\r\n$3\r\nSET\r\n$1\r\nb";
    fs::write(dir.aof(), [SET_A, &partial[..]].concat()).unwrap();

    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    assert_eq!(send(&mut c, &["GET", "a"]), "$1\r\n1\r\n");
    #[cfg(feature = "full")]
    assert_eq!(send(&mut c, &["DBSIZE"]), ":1\r\n");
    assert_eq!(fs::metadata(dir.aof()).unwrap().len(), SET_A.len() as u64);
}

#[test]
fn a_corrupt_aof_stops_the_server_from_starting() {
    let dir = TempDir::new();
    fs::write(dir.aof(), [SET_A, b"?garbage\r\n", SET_A].concat()).unwrap();

    let mut server = Server::spawn(&dir.aof(), "always");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            assert!(!status.success());
            return;
        }
        assert!(Instant::now() < deadline, "server kept running");
        sleep(Duration::from_millis(50));
    }
}

#[test]
fn an_invalid_fsync_policy_stops_the_server_from_starting() {
    let dir = TempDir::new();
    let mut server = Server::spawn(&dir.aof(), "bogus");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            assert!(!status.success());
            return;
        }
        assert!(Instant::now() < deadline, "server kept running");
        sleep(Duration::from_millis(50));
    }
}

#[cfg(feature = "full")]
#[test]
fn pipelined_commands_are_answered_in_order() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    let batch = b"*3\r\n$3\r\nSET\r\n$1\r\na\r\n$1\r\n1\r\n\
*2\r\n$3\r\nGET\r\n$1\r\na\r\n\
*1\r\n$6\r\nDBSIZE\r\n";
    let expected = "+OK\r\n$1\r\n1\r\n:1\r\n";

    assert_eq!(send_raw(&mut c, batch, expected.len()), expected);
}

#[test]
fn a_large_pipeline_is_answered_in_full() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    let count = 5000;
    let mut batch = Vec::new();
    for i in 0..count {
        let key = format!("k{i}");
        batch.extend_from_slice(
            format!("*3\r\n$3\r\nSET\r\n${}\r\n{key}\r\n$1\r\nv\r\n", key.len()).as_bytes(),
        );
    }

    let reply = send_raw(&mut c, &batch, count * 5);
    assert_eq!(reply, "+OK\r\n".repeat(count));
    let last = format!("k{}", count - 1);
    assert_eq!(send(&mut c, &["GET", last.as_str()]), "$1\r\nv\r\n");
}

#[test]
fn small_pipelined_batches_are_not_delayed() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    let batch = b"*1\r\n$4\r\nPING\r\n".repeat(16);
    let expected = "+PONG\r\n".repeat(16);

    let started = Instant::now();
    for _ in 0..100 {
        assert_eq!(send_raw(&mut c, &batch, expected.len()), expected);
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "100 batches of 16 commands took {elapsed:?}"
    );
}

#[test]
fn replies_before_a_protocol_error_are_still_sent() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    c.write_all(b"SET k v\r\nGET \"abc\r\n").unwrap();
    assert_eq!(
        read_until_closed(&mut c),
        "+OK\r\n-ERR Protocol error: unbalanced quotes in request\r\n"
    );
}

#[test]
fn a_command_split_across_two_writes_is_still_answered() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    let command = b"*3\r\n$3\r\nSET\r\n$1\r\na\r\n$1\r\n1\r\n";
    let (first, second) = command.split_at(11);

    c.write_all(first).unwrap();
    c.flush().unwrap();
    sleep(Duration::from_millis(150));

    assert_eq!(send_raw(&mut c, second, 5), "+OK\r\n");
    assert_eq!(send(&mut c, &["GET", "a"]), "$1\r\n1\r\n");
}

#[test]
fn a_bad_command_does_not_close_the_connection() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    assert!(send(&mut c, &["NOPE"]).starts_with("-ERR unknown command"));
    assert_eq!(
        send(&mut c, &["GET"]),
        "-ERR wrong number of arguments for 'get' command\r\n"
    );
    assert_eq!(send(&mut c, &["PING"]), "+PONG\r\n");
}

#[test]
fn a_protocol_error_closes_the_connection() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    c.write_all(b"*1\r\n?bad\r\n").unwrap();
    assert_eq!(read_until_closed(&mut c), "-ERR Protocol error\r\n");
}

#[test]
fn inline_commands_are_read_line_by_line() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    let reply = send_raw(
        &mut c,
        b"SET k \"a b\"\r\nGET k\nPING\n\r\n  \nSET e ''\nGET e\n*1\r\n$4\r\nPING\r\nset q 'it\\'s'\nget q\nNOPE x\n",
        86,
    );
    assert_eq!(
        reply,
        "+OK\r\n$3\r\na b\r\n+PONG\r\n+OK\r\n$0\r\n\r\n+PONG\r\n+OK\r\n$4\r\nit's\r\n-ERR unknown command 'NOPE', with args beginning with: 'x' \r\n"
    );
}

#[test]
fn an_inline_command_can_arrive_in_pieces() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    c.write_all(b"SET k ").unwrap();
    c.flush().unwrap();
    sleep(Duration::from_millis(50));
    assert_eq!(
        send_raw(&mut c, b"v\r\nGET k\r\n", 12),
        "+OK\r\n$1\r\nv\r\n"
    );
}

#[test]
fn unbalanced_quotes_close_the_connection() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    c.write_all(b"GET \"abc\r\n").unwrap();
    assert_eq!(
        read_until_closed(&mut c),
        "-ERR Protocol error: unbalanced quotes in request\r\n"
    );
}

#[test]
fn an_inline_line_over_64_kib_closes_the_connection() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    c.write_all(&vec![b'a'; 64 * 1024 + 1]).unwrap();
    assert_eq!(
        read_until_closed(&mut c),
        "-ERR Protocol error: too big inline request\r\n"
    );
}

#[test]
fn a_pipe_marker_comes_back_and_is_not_logged() {
    let dir = TempDir::new();
    let mut server = Server::start(&dir.aof());
    let mut c = server.connect();

    let marker = "0123456789abcdefghij";
    let mut request = SET_A.to_vec();
    request.extend_from_slice(b"\r\n*2\r\n$4\r\nECHO\r\n$20\r\n");
    request.extend_from_slice(marker.as_bytes());
    request.extend_from_slice(b"\r\n");
    assert_eq!(
        send_raw(&mut c, &request, 31),
        format!("+OK\r\n$20\r\n{marker}\r\n")
    );
    drop(c);
    server.stop();

    let aof = fs::read(dir.aof()).unwrap();
    assert_eq!(aof, SET_A);
}

#[test]
fn inline_writes_survive_a_restart() {
    let dir = TempDir::new();
    let mut server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(
        send_raw(&mut c, b"SET k \"a b\"\r\nDEL missing\r\n", 9),
        "+OK\r\n:0\r\n"
    );
    drop(c);
    server.stop();

    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["GET", "k"]), "$3\r\na b\r\n");
}

#[test]
fn a_request_over_the_buffer_limit_closes_the_connection() {
    const MAX_BULK_LEN: usize = 64 * 1024 * 1024;
    const MAX_BUFFER_SIZE: usize = 128 * 1024 * 1024;
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    let mut request = format!("*3\r\n${MAX_BULK_LEN}\r\n").into_bytes();
    request.resize(request.len() + MAX_BULK_LEN, b'x');
    request.extend_from_slice(format!("\r\n${MAX_BULK_LEN}\r\n").as_bytes());
    request.resize(MAX_BUFFER_SIZE + 1, b'y');

    let reply = "-ERR Protocol error: request too large\r\n";
    assert_eq!(send_raw(&mut c, &request, reply.len()), reply);
    let mut rest = [0u8; 1];
    assert_eq!(c.read(&mut rest).unwrap(), 0);
}

#[test]
fn writes_from_many_clients_are_all_restored() {
    let dir = TempDir::new();
    let mut server = Server::start(&dir.aof());
    let port = server.port;

    let workers: Vec<_> = (0..4)
        .map(|w| {
            std::thread::spawn(move || {
                let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
                c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                for i in 0..25 {
                    let key = format!("k-{w}-{i}");
                    assert_eq!(send(&mut c, &["SET", &key, "v"]), "+OK\r\n");
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    server.stop();

    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    #[cfg(feature = "full")]
    assert_eq!(send(&mut c, &["DBSIZE"]), ":100\r\n");
    assert_eq!(send(&mut c, &["GET", "k-3-24"]), "$1\r\nv\r\n");
}

#[test]
fn data_survives_a_restart_under_every_fsync_policy() {
    for policy in ["always", "everysec", "no"] {
        let dir = TempDir::new();
        let mut server = Server::start_with(&dir.aof(), policy);
        let mut c = server.connect();
        assert_eq!(send(&mut c, &["SET", "a", "1"]), "+OK\r\n", "{policy}");
        #[cfg(feature = "full")]
        assert_eq!(send(&mut c, &["RPUSH", "l", "x"]), ":1\r\n", "{policy}");
        drop(c);
        server.stop();

        let server = Server::start_with(&dir.aof(), policy);
        let mut c = server.connect();
        assert_eq!(send(&mut c, &["GET", "a"]), "$1\r\n1\r\n", "{policy}");
        #[cfg(feature = "full")]
        assert_eq!(send(&mut c, &["LLEN", "l"]), ":1\r\n", "{policy}");
    }
}

#[test]
fn the_fsync_policy_name_is_case_insensitive() {
    let dir = TempDir::new();
    let server = Server::start_with(&dir.aof(), "EverySec");
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["PING"]), "+PONG\r\n");
}

#[cfg(feature = "full")]
#[test]
fn invalid_purge_settings_stop_the_server_from_starting() {
    for (name, value) in [
        ("PURGE_LIMIT", "0"),
        ("PURGE_LIMIT", "abc"),
        ("PURGE_INTERVAL", "0"),
        ("PURGE_INTERVAL", "-5"),
    ] {
        let dir = TempDir::new();
        let mut server = Server::spawn_with_env(&dir.aof(), "always", &[(name, value)]);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = server.child.try_wait().unwrap() {
                assert!(!status.success(), "{name}={value}");
                break;
            }
            assert!(Instant::now() < deadline, "{name}={value} kept running");
            sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(not(feature = "full"))]
#[test]
fn lite_data_survives_a_restart() {
    let dir = TempDir::new();
    let mut server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["SET", "a", "1"]), "+OK\r\n");
    assert_eq!(send(&mut c, &["SET", "b", "2"]), "+OK\r\n");
    assert_eq!(send(&mut c, &["DEL", "a"]), ":1\r\n");
    drop(c);
    server.stop();

    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["GET", "a"]), "$-1\r\n");
    assert_eq!(send(&mut c, &["GET", "b"]), "$1\r\n2\r\n");
}

#[cfg(not(feature = "full"))]
#[test]
fn lite_rejects_full_only_commands() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    for parts in [
        &["TTL", "k"][..],
        &["EXPIRE", "k", "10"][..],
        &["LPUSH", "l", "x"][..],
        &["HSET", "h", "f", "v"][..],
        &["TYPE", "k"][..],
        &["REWRITEAOF"][..],
        &["EXISTS", "k"][..],
        &["SETNX", "k", "v"][..],
        &["MSET", "k", "v"][..],
        &["MGET", "k"][..],
        &["APPEND", "k", "v"][..],
        &["INCR", "k"][..],
        &["DECR", "k"][..],
        &["INCRBY", "k", "1"][..],
        &["DECRBY", "k", "1"][..],
        &["KEYS", "*"][..],
        &["SCAN", "0"][..],
    ] {
        let reply = send(&mut c, parts);
        assert!(
            reply.starts_with("-ERR unknown command"),
            "{parts:?}: {reply:?}"
        );
    }
    assert_eq!(
        send(&mut c, &["SET", "k", "v", "EX", "10"]),
        "-ERR syntax error\r\n"
    );
    assert_eq!(send(&mut c, &["PING"]), "+PONG\r\n");
    assert_eq!(send(&mut c, &["DBSIZE"]), ":0\r\n");
}

#[cfg(not(feature = "full"))]
#[test]
fn lite_refuses_an_aof_written_by_the_full_build() {
    let dir = TempDir::new();
    let rpush = b"*3\r\n$5\r\nRPUSH\r\n$1\r\nl\r\n$1\r\nx\r\n";
    fs::write(dir.aof(), [SET_A, &rpush[..]].concat()).unwrap();
    let before = fs::read(dir.aof()).unwrap();

    let mut server = Server::spawn(&dir.aof(), "always");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            assert!(!status.success());
            break;
        }
        assert!(Instant::now() < deadline, "server kept running");
        sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read(dir.aof()).unwrap(), before);
}

#[test]
fn a_shutdown_signal_stops_the_server_cleanly_and_keeps_the_data() {
    for signal in ["TERM", "INT"] {
        let dir = TempDir::new();
        let mut server = Server::start(&dir.aof());
        let mut c = server.connect();
        assert_eq!(send(&mut c, &["SET", "a", "1"]), "+OK\r\n", "SIG{signal}");

        server.signal(signal);
        let status = server.wait_for_exit(Duration::from_secs(5));
        assert!(status.success(), "SIG{signal}: {status}");

        let mut rest = Vec::new();
        assert_eq!(c.read_to_end(&mut rest).unwrap(), 0, "SIG{signal}");
        drop(c);

        let server = Server::start(&dir.aof());
        let mut c = server.connect();
        assert_eq!(send(&mut c, &["GET", "a"]), "$1\r\n1\r\n", "SIG{signal}");
    }
}

fn connect_and_ping(server: &Server) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut c = server.connect();
        if send(&mut c, &["PING"]) == "+PONG\r\n" {
            return c;
        }
        assert!(Instant::now() < deadline, "no free client slot");
        sleep(Duration::from_millis(20));
    }
}

fn read_until_closed(stream: &mut TcpStream) -> String {
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    String::from_utf8(reply).unwrap()
}

#[test]
fn a_client_over_max_clients_is_rejected_until_a_slot_frees() {
    let dir = TempDir::new();
    let mut server = Server::spawn_with_env(&dir.aof(), "always", &[("MAX_CLIENTS", "2")]);
    server.wait_until_ready();

    let first = connect_and_ping(&server);
    let mut second = connect_and_ping(&server);

    let mut extra = server.connect();
    assert_eq!(
        read_until_closed(&mut extra),
        "-ERR max number of clients reached\r\n"
    );
    assert_eq!(send(&mut second, &["PING"]), "+PONG\r\n");

    drop(first);
    let mut replacement = connect_and_ping(&server);
    assert_eq!(send(&mut replacement, &["SET", "k", "v"]), "+OK\r\n");
}

#[test]
fn an_idle_connection_is_closed_after_the_timeout() {
    let dir = TempDir::new();
    let mut server = Server::spawn_with_env(&dir.aof(), "always", &[("IDLE_TIMEOUT", "1")]);
    server.wait_until_ready();
    let mut c = server.connect();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

    for _ in 0..3 {
        sleep(Duration::from_millis(600));
        assert_eq!(send(&mut c, &["PING"]), "+PONG\r\n");
    }

    let idle_since = Instant::now();
    assert_eq!(read_until_closed(&mut c), "");
    let idle = idle_since.elapsed();
    assert!(idle >= Duration::from_millis(900), "closed after {idle:?}");
    assert!(idle < Duration::from_secs(3), "closed after {idle:?}");
}

#[test]
fn an_idle_timeout_of_zero_keeps_connections_open() {
    let dir = TempDir::new();
    let mut server = Server::spawn_with_env(&dir.aof(), "always", &[("IDLE_TIMEOUT", "0")]);
    server.wait_until_ready();
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["PING"]), "+PONG\r\n");

    sleep(Duration::from_millis(1500));
    assert_eq!(send(&mut c, &["PING"]), "+PONG\r\n");
}

#[test]
fn invalid_connection_limits_stop_the_server_from_starting() {
    for (name, value) in [
        ("MAX_CLIENTS", "0"),
        ("MAX_CLIENTS", "abc"),
        ("IDLE_TIMEOUT", "-1"),
        ("IDLE_TIMEOUT", "abc"),
    ] {
        let dir = TempDir::new();
        let mut server = Server::spawn_with_env(&dir.aof(), "always", &[(name, value)]);
        let status = server.wait_for_exit(Duration::from_secs(5));
        assert!(!status.success(), "{name}={value}");
    }
}

#[test]
fn an_invalid_log_level_stops_the_server_from_starting() {
    let dir = TempDir::new();
    let mut server = Server::spawn_with_env(&dir.aof(), "always", &[("LOG_LEVEL", "bogus")]);
    let status = server.wait_for_exit(Duration::from_secs(5));
    assert!(!status.success());
    assert!(!dir.aof().exists());
}

#[test]
fn the_log_level_name_is_case_insensitive() {
    let dir = TempDir::new();
    let mut server = Server::spawn_with_stdout(
        &dir.aof(),
        "always",
        &[("LOG_LEVEL", "debug")],
        Stdio::piped(),
    );
    server.wait_until_ready();
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["PING"]), "+PONG\r\n");
    drop(c);
    server.stop();

    let mut out = String::new();
    server
        .child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(out.contains("[DEBUG]"), "{out}");
}

fn healthcheck(port: u16, aof: &PathBuf) -> std::process::Output {
    healthcheck_with_env(port, aof, &[])
}

fn healthcheck_with_env(port: u16, aof: &PathBuf, extra: &[(&str, &str)]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_minidis"))
        .arg("healthcheck")
        .env("BIND_ADDR", "127.0.0.1")
        .env("EXPOSE_PORT", port.to_string())
        .env("AOF_PATH", aof)
        .env_remove("REQUIREPASS")
        .envs(extra.iter().copied())
        .output()
        .unwrap()
}

#[test]
fn healthcheck_passes_while_the_server_is_up() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());

    let output = healthcheck(server.port, &dir.aof());

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn healthcheck_fails_without_a_server_and_leaves_the_aof_alone() {
    let dir = TempDir::new();
    let port = PORT.fetch_add(1, Ordering::SeqCst);

    let output = healthcheck(port, &dir.aof());

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("healthcheck failed:"));
    assert!(!dir.aof().exists());
}

#[test]
fn healthcheck_fails_on_an_unexpected_reply() {
    let dir = TempDir::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let fake_server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 14];
        stream.read_exact(&mut request).unwrap();
        assert_eq!(&request, b"*1\r\n$4\r\nPING\r\n");
        stream.write_all(b"-ERR nope\r\n").unwrap();
    });

    let output = healthcheck(port, &dir.aof());
    fake_server.join().unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected PING reply"));
}

#[test]
fn healthcheck_authenticates_when_requirepass_is_set() {
    let dir = TempDir::new();
    let server = Server::start_with_password(&dir.aof(), PASSWORD);

    let output = healthcheck_with_env(server.port, &dir.aof(), &[("REQUIREPASS", PASSWORD)]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = healthcheck_with_env(server.port, &dir.aof(), &[("REQUIREPASS", "wrong")]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected AUTH reply"));

    let output = healthcheck(server.port, &dir.aof());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected PING reply"));
}

#[test]
fn requirepass_rejects_commands_until_auth_succeeds() {
    let dir = TempDir::new();
    let server = Server::start_with_password(&dir.aof(), PASSWORD);
    let mut c = server.connect();

    assert_eq!(send(&mut c, &["GET", "k"]), NOAUTH);
    assert_eq!(send(&mut c, &["PING"]), NOAUTH);
    #[cfg(feature = "full")]
    assert_eq!(send(&mut c, &["INCRBY", "k", "x"]), NOAUTH);
    assert!(send(&mut c, &["NOPE"]).starts_with("-ERR unknown command 'NOPE'"));
    assert_eq!(
        send(&mut c, &["GET"]),
        "-ERR wrong number of arguments for 'get' command\r\n"
    );

    assert_eq!(send(&mut c, &["AUTH", "wrong"]), WRONGPASS);
    assert_eq!(send(&mut c, &["GET", "k"]), NOAUTH);

    assert_eq!(send(&mut c, &["AUTH", PASSWORD]), "+OK\r\n");
    assert_eq!(send(&mut c, &["SET", "k", "v"]), "+OK\r\n");
    assert_eq!(send(&mut c, &["GET", "k"]), "$1\r\nv\r\n");

    assert_eq!(send(&mut c, &["AUTH", "wrong"]), WRONGPASS);
    assert_eq!(send(&mut c, &["GET", "k"]), "$1\r\nv\r\n");

    let mut other = server.connect();
    assert_eq!(send(&mut other, &["GET", "k"]), NOAUTH);
}

#[test]
fn auth_accepts_only_the_default_user() {
    let dir = TempDir::new();
    let server = Server::start_with_password(&dir.aof(), PASSWORD);
    let mut c = server.connect();

    assert_eq!(send(&mut c, &["AUTH", "other", PASSWORD]), WRONGPASS);
    assert_eq!(send(&mut c, &["AUTH", "default", "wrong"]), WRONGPASS);
    assert_eq!(send(&mut c, &["AUTH", "default", PASSWORD]), "+OK\r\n");
    assert_eq!(send(&mut c, &["GET", "missing"]), "$-1\r\n");
}

#[test]
fn hello_auth_authenticates_and_switches_the_protocol() {
    let dir = TempDir::new();
    let server = Server::start_with_password(&dir.aof(), PASSWORD);
    let mut c = server.connect();

    assert!(
        send(&mut c, &["HELLO", "3"])
            .starts_with("-NOAUTH HELLO must be called with the client already authenticated")
    );
    assert_eq!(
        send(&mut c, &["HELLO", "3", "AUTH", "default"]),
        "-ERR Syntax error in HELLO option 'AUTH'\r\n"
    );
    assert_eq!(
        send(&mut c, &["HELLO", "3", "AUTH", "default", "wrong"]),
        WRONGPASS
    );
    assert_eq!(send(&mut c, &["GET", "missing"]), NOAUTH);

    let reply = send(&mut c, &["HELLO", "3", "AUTH", "default", PASSWORD]);
    assert!(reply.starts_with("%7\r\n"), "{reply:?}");
    assert_eq!(send(&mut c, &["GET", "missing"]), "_\r\n");
}

#[test]
fn failed_hello_auth_keeps_the_protocol() {
    let dir = TempDir::new();
    let server = Server::start_with_password(&dir.aof(), PASSWORD);
    let mut c = server.connect();

    assert_eq!(
        send(&mut c, &["HELLO", "3", "AUTH", "default", "wrong"]),
        WRONGPASS
    );
    assert_eq!(send(&mut c, &["AUTH", PASSWORD]), "+OK\r\n");
    assert_eq!(send(&mut c, &["GET", "missing"]), "$-1\r\n");
}

#[test]
fn auth_without_requirepass_follows_redis() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    assert_eq!(
        send(&mut c, &["AUTH", "pw"]),
        "-ERR AUTH <password> called without any password configured for the default user. Are you sure your configuration is correct?\r\n"
    );
    assert_eq!(send(&mut c, &["AUTH", "default", "anything"]), "+OK\r\n");
    assert_eq!(send(&mut c, &["AUTH", "other", "anything"]), WRONGPASS);
    let reply = send(&mut c, &["HELLO", "3", "AUTH", "default", "anything"]);
    assert!(reply.starts_with("%7\r\n"), "{reply:?}");
    assert_eq!(send(&mut c, &["GET", "missing"]), "_\r\n");
}

fn hello_id(reply: &str) -> u64 {
    reply
        .split("$2\r\nid\r\n:")
        .nth(1)
        .and_then(|rest| rest.split("\r\n").next())
        .unwrap_or_else(|| panic!("no id in {reply:?}"))
        .parse()
        .unwrap()
}

#[test]
fn hello_3_switches_the_connection_to_resp3_and_hello_2_switches_back() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    assert_eq!(send(&mut c, &["GET", "missing"]), "$-1\r\n");

    let reply = send(&mut c, &["HELLO", "3"]);
    let version = env!("CARGO_PKG_VERSION");
    assert!(reply.starts_with("%7\r\n"), "{reply:?}");
    for part in [
        "$6\r\nserver\r\n$7\r\nminidis\r\n".to_owned(),
        format!("$7\r\nversion\r\n${}\r\n{version}\r\n", version.len()),
        "$5\r\nproto\r\n:3\r\n".to_owned(),
        "$4\r\nmode\r\n$10\r\nstandalone\r\n".to_owned(),
        "$4\r\nrole\r\n$6\r\nmaster\r\n".to_owned(),
        "$7\r\nmodules\r\n*0\r\n".to_owned(),
    ] {
        assert!(reply.contains(&part), "{part:?} missing from {reply:?}");
    }
    hello_id(&reply);
    assert_eq!(send(&mut c, &["GET", "missing"]), "_\r\n");

    let reply = send(&mut c, &["HELLO", "2"]);
    assert!(reply.starts_with("*14\r\n"), "{reply:?}");
    assert!(reply.contains("$5\r\nproto\r\n:2\r\n"), "{reply:?}");
    assert_eq!(send(&mut c, &["GET", "missing"]), "$-1\r\n");
}

#[test]
fn hello_without_a_version_keeps_the_current_protocol() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    let reply = send(&mut c, &["HELLO"]);
    assert!(reply.starts_with("*14\r\n"), "{reply:?}");
    assert!(reply.contains("$5\r\nproto\r\n:2\r\n"), "{reply:?}");

    send(&mut c, &["HELLO", "3"]);
    let reply = send(&mut c, &["HELLO"]);
    assert!(reply.starts_with("%7\r\n"), "{reply:?}");
    assert!(reply.contains("$5\r\nproto\r\n:3\r\n"), "{reply:?}");
    assert_eq!(send(&mut c, &["GET", "missing"]), "_\r\n");
}

#[test]
fn hello_with_an_unsupported_version_replies_noproto_and_keeps_the_protocol() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    let noproto = "-NOPROTO unsupported protocol version\r\n";

    assert_eq!(send(&mut c, &["HELLO", "4"]), noproto);
    assert_eq!(send(&mut c, &["GET", "missing"]), "$-1\r\n");

    send(&mut c, &["HELLO", "3"]);
    assert_eq!(send(&mut c, &["HELLO", "4"]), noproto);
    assert_eq!(send(&mut c, &["GET", "missing"]), "_\r\n");
}

#[test]
fn the_protocol_and_the_client_id_belong_to_the_connection() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut a = server.connect();
    let mut b = server.connect();

    let id_a = hello_id(&send(&mut a, &["HELLO", "3"]));
    let id_b = hello_id(&send(&mut b, &["HELLO", "2"]));
    assert_ne!(id_a, id_b);
    assert_eq!(send(&mut a, &["GET", "missing"]), "_\r\n");
    assert_eq!(send(&mut b, &["GET", "missing"]), "$-1\r\n");
}

#[cfg(feature = "full")]
#[test]
fn hgetall_replies_as_a_map_after_hello_3() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    assert_eq!(send(&mut c, &["HSET", "h", "f", "v"]), ":1\r\n");
    assert_eq!(
        send(&mut c, &["HGETALL", "h"]),
        "*2\r\n$1\r\nf\r\n$1\r\nv\r\n"
    );
    send(&mut c, &["HELLO", "3"]);
    assert_eq!(
        send(&mut c, &["HGETALL", "h"]),
        "%1\r\n$1\r\nf\r\n$1\r\nv\r\n"
    );
}

#[test]
fn info_reports_that_the_server_is_not_loading() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    let all = send(&mut c, &["INFO"]);
    assert!(all.starts_with('$'), "{all:?}");
    assert!(all.contains("# Server\r\n"), "{all:?}");
    assert!(all.contains("# Persistence\r\nloading:0\r\n"), "{all:?}");

    let server_only = send(&mut c, &["INFO", "server"]);
    assert!(server_only.contains("# Server\r\n"), "{server_only:?}");
    assert!(!server_only.contains("loading"), "{server_only:?}");
}

fn info_field(reply: &str, field: &str) -> u64 {
    reply
        .split("\r\n")
        .find_map(|line| line.strip_prefix(&format!("{field}:")))
        .unwrap_or_else(|| panic!("no {field} in {reply:?}"))
        .parse()
        .unwrap()
}

#[test]
fn info_reports_client_and_command_counters() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut a = server.connect();
    let mut b = server.connect();

    assert_eq!(send(&mut a, &["PING"]), "+PONG\r\n");
    assert_eq!(send(&mut a, &["PING"]), "+PONG\r\n");
    assert_eq!(send(&mut b, &["PING"]), "+PONG\r\n");

    let stats = send(&mut a, &["INFO", "stats"]);
    assert!(stats.contains("# Stats\r\n"), "{stats:?}");
    assert_eq!(info_field(&stats, "total_commands_processed"), 4);
    assert_eq!(info_field(&stats, "total_connections_received"), 3);

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let clients = send(&mut a, &["INFO", "clients"]);
        if info_field(&clients, "connected_clients") == 2 {
            break;
        }
        assert!(Instant::now() < deadline, "{clients:?}");
        sleep(Duration::from_millis(20));
    }

    drop(b);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let clients = send(&mut a, &["INFO", "clients"]);
        if info_field(&clients, "connected_clients") == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "{clients:?}");
        sleep(Duration::from_millis(20));
    }
}

#[test]
fn client_handshake_commands_are_accepted() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut c = server.connect();

    assert_eq!(
        send(&mut c, &["CLIENT", "SETINFO", "LIB-NAME", "redis-py"]),
        "+OK\r\n"
    );
    assert_eq!(
        send(&mut c, &["CLIENT", "SETINFO", "LIB-VER", "8.1.0"]),
        "+OK\r\n"
    );
    assert_eq!(send(&mut c, &["COMMAND"]), "*0\r\n");
    assert_eq!(send(&mut c, &["COMMAND", "DOCS"]), "*0\r\n");
    send(&mut c, &["HELLO", "3"]);
    assert_eq!(send(&mut c, &["COMMAND", "DOCS"]), "%0\r\n");
    assert_eq!(send(&mut c, &["PING"]), "+PONG\r\n");
}

#[cfg(feature = "full")]
#[test]
fn string_commands_survive_a_restart_and_keep_ttls() {
    let dir = TempDir::new();
    let mut server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(send(&mut c, &["SETNX", "a", "1"]), ":1\r\n");
    assert_eq!(send(&mut c, &["SETNX", "a", "2"]), ":0\r\n");
    assert_eq!(send(&mut c, &["MSET", "b", "x", "c", "y"]), "+OK\r\n");
    assert_eq!(send(&mut c, &["APPEND", "b", "z"]), ":2\r\n");
    assert_eq!(send(&mut c, &["INCR", "n"]), ":1\r\n");
    assert_eq!(send(&mut c, &["INCR", "n"]), ":2\r\n");
    assert_eq!(send(&mut c, &["DECR", "n"]), ":1\r\n");
    assert_eq!(send(&mut c, &["INCRBY", "n", "10"]), ":11\r\n");
    assert_eq!(send(&mut c, &["DECRBY", "n", "10"]), ":1\r\n");
    assert_eq!(send(&mut c, &["SET", "t", "5", "EX", "100"]), "+OK\r\n");
    assert_eq!(send(&mut c, &["INCR", "t"]), ":6\r\n");
    assert_eq!(send(&mut c, &["APPEND", "t", "0"]), ":2\r\n");
    assert!(send(&mut c, &["INCR", "b"]).starts_with("-ERR value is not an integer"));
    drop(c);
    server.stop();

    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    assert_eq!(
        send(&mut c, &["MGET", "a", "b", "c", "n", "t"]),
        "*5\r\n$1\r\n1\r\n$2\r\nxz\r\n$1\r\ny\r\n$1\r\n1\r\n$2\r\n60\r\n"
    );
    let ttl = integer(&send(&mut c, &["TTL", "t"]));
    assert!(ttl > 0 && ttl <= 100, "{ttl}");
    assert_eq!(
        send(&mut c, &["EXISTS", "a", "b", "t", "missing"]),
        ":3\r\n"
    );
}

#[cfg(feature = "full")]
fn bulk_strings(reply: &str) -> Vec<String> {
    let mut lines = reply.split("\r\n");
    let mut out = Vec::new();
    while let Some(line) = lines.next() {
        if line.starts_with('$') && line != "$-1" {
            out.push(lines.next().unwrap().to_owned());
        }
    }
    out
}

#[cfg(feature = "full")]
#[test]
fn keys_and_scan_list_keys_after_a_restart() {
    let dir = TempDir::new();
    let mut server = Server::start(&dir.aof());
    let mut c = server.connect();
    for i in 0..30 {
        let key = format!("user:{i}");
        assert_eq!(send(&mut c, &["SET", key.as_str(), "v"]), "+OK\r\n");
    }
    assert_eq!(send(&mut c, &["RPUSH", "queue", "x"]), ":1\r\n");
    assert_eq!(send(&mut c, &["DEL", "user:0"]), ":1\r\n");
    drop(c);
    server.stop();

    let server = Server::start(&dir.aof());
    let mut c = server.connect();
    let mut users: Vec<String> = (1..30).map(|i| format!("user:{i}")).collect();
    users.sort();
    let mut keys = bulk_strings(&send(&mut c, &["KEYS", "user:*"]));
    keys.sort();
    assert_eq!(keys, users);

    let mut cursor = "0".to_owned();
    let mut scanned = Vec::new();
    loop {
        let reply = send(&mut c, &["SCAN", cursor.as_str(), "COUNT", "4"]);
        let mut parts = bulk_strings(&reply);
        cursor = parts.remove(0);
        scanned.extend(parts);
        if cursor == "0" {
            break;
        }
    }
    scanned.sort();
    let mut all = users.clone();
    all.push("queue".to_owned());
    all.sort();
    assert_eq!(scanned, all);
}

fn http_body(response: &str) -> &str {
    response
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no header end: {response:?}"))
        .1
}

#[test]
fn metrics_endpoint_serves_the_prometheus_text_format() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());

    let response = server.http_get("/metrics");

    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let mut headers = head.lines();
    assert_eq!(headers.next(), Some("HTTP/1.1 200 OK"));
    let headers: Vec<&str> = headers.collect();
    assert!(headers.contains(&"Content-Type: text/plain; version=0.0.4"));
    assert!(headers.contains(&format!("Content-Length: {}", body.len()).as_str()));
    assert!(body.contains("# TYPE minidis_commands_processed_total counter\n"));
    assert!(body.ends_with('\n'));
}

#[test]
fn metrics_endpoint_counts_commands_errors_and_keys() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut stream = server.connect();

    assert_eq!(send(&mut stream, &["SET", "a", "1"]), "+OK\r\n");
    assert_eq!(send(&mut stream, &["SET", "b", "2"]), "+OK\r\n");
    assert_eq!(send(&mut stream, &["GET", "a"]), "$1\r\n1\r\n");
    assert!(send(&mut stream, &["NOSUCHCOMMAND"]).starts_with("-ERR "));

    let response = server.http_get("/metrics");
    let lines: Vec<&str> = http_body(&response).lines().collect();

    for expected in [
        "minidis_commands_processed_total{command=\"set\"} 2",
        "minidis_commands_processed_total{command=\"get\"} 1",
        "minidis_command_errors_total{code=\"ERR\"} 1",
        "minidis_keys 2",
    ] {
        assert!(lines.contains(&expected), "missing {expected:?}");
    }
    let aof_size = fs::metadata(dir.aof()).unwrap().len();
    assert!(lines.contains(&format!("minidis_aof_size_bytes {aof_size}").as_str()));
}

#[test]
fn metrics_endpoint_answers_404_for_other_paths() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());

    for path in ["/", "/metricsx", "/health"] {
        let response = server.http_get(path);
        assert!(
            response.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{path}: {response:?}"
        );
    }
}

fn read_http_response(stream: &mut TcpStream) -> String {
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !response.is_empty() => {
                break;
            }
            Err(e) => panic!("read failed after {} bytes: {e}", response.len()),
        }
    }
    String::from_utf8(response).unwrap()
}

#[test]
fn metrics_endpoint_reads_a_request_split_across_writes() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut stream = server.metrics_connect();

    stream.write_all(b"GET /met").unwrap();
    sleep(Duration::from_millis(200));
    stream.write_all(b"rics HTTP/1.1\r\nHost: local").unwrap();
    sleep(Duration::from_millis(200));
    stream.write_all(b"host\r\n\r\n").unwrap();

    let response = read_http_response(&mut stream);
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response:?}");
    assert!(response.contains("minidis_build_info{"), "{response:?}");
}

#[test]
fn metrics_endpoint_rejects_oversized_headers() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut stream = server.metrics_connect();

    let request = format!(
        "GET /metrics HTTP/1.1\r\nX-Padding: {}\r\n",
        "a".repeat(9 * 1024)
    );
    stream.write_all(request.as_bytes()).unwrap();

    let response = read_http_response(&mut stream);
    assert!(
        response.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"),
        "{response:?}"
    );
}

#[test]
fn metrics_endpoint_closes_when_the_client_hangs_up_mid_request() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut stream = server.metrics_connect();

    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: local")
        .unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();

    let started = Instant::now();
    assert_eq!(read_http_response(&mut stream), "");
    assert!(started.elapsed() < Duration::from_secs(2));

    assert!(
        server
            .http_get("/metrics")
            .starts_with("HTTP/1.1 200 OK\r\n")
    );
}

#[test]
fn metrics_endpoint_closes_an_idle_connection() {
    let dir = TempDir::new();
    let server = Server::start(&dir.aof());
    let mut stream = server.metrics_connect();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let started = Instant::now();
    let mut buf = [0u8; 16];
    let n = stream.read(&mut buf).unwrap();
    assert_eq!(n, 0);
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(4), "{waited:?}");
    assert!(waited < Duration::from_secs(8), "{waited:?}");

    assert!(
        server
            .http_get("/metrics")
            .starts_with("HTTP/1.1 200 OK\r\n")
    );
}
