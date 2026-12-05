use std::{
    fmt::Write,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use crate::command::{Command, CommandError};

pub struct Metrics {
    connected_clients: AtomicU64,
    connections_received_total: AtomicU64,
    commands_processed_total: [AtomicU64; Command::COUNT],
    command_errors_total: [AtomicU64; CommandError::CODES.len() + 1],
    #[cfg(feature = "full")]
    expired_keys_total: AtomicU64,
    started_at: Instant,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            connected_clients: AtomicU64::new(0),
            connections_received_total: AtomicU64::new(0),
            commands_processed_total: [const { AtomicU64::new(0) }; Command::COUNT],
            command_errors_total: [const { AtomicU64::new(0) }; CommandError::CODES.len() + 1],
            #[cfg(feature = "full")]
            expired_keys_total: AtomicU64::new(0),
            started_at: Instant::now(),
        }
    }

    pub fn client_connected(&self) {
        self.connected_clients.fetch_add(1, Ordering::Relaxed);
        self.connections_received_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn client_disconnected(&self) {
        self.connected_clients.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn count_command(&self, cmd: &Command) {
        self.commands_processed_total[cmd.index()].fetch_add(1, Ordering::Relaxed);
    }

    pub fn count_error(&self, code: &str) {
        let i = CommandError::CODES
            .iter()
            .position(|c| *c == code)
            .unwrap_or(CommandError::CODES.len());
        self.command_errors_total[i].fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(feature = "full")]
    pub fn count_expired(&self, n: u64) {
        self.expired_keys_total.fetch_add(n, Ordering::Relaxed);
    }

    pub fn connected_clients(&self) -> u64 {
        self.connected_clients.load(Ordering::Relaxed)
    }

    pub fn connections_received(&self) -> u64 {
        self.connections_received_total.load(Ordering::Relaxed)
    }

    pub fn commands_processed(&self) -> u64 {
        self.commands_processed_total
            .iter()
            .map(|n| n.load(Ordering::Relaxed))
            .sum()
    }

    pub fn render(&self, keys: usize, aof_size: u64) -> String {
        let mut out = String::new();

        write_header(
            &mut out,
            "minidis_connected_clients",
            "Number of currently connected clients.",
            "gauge",
        );
        writeln!(
            out,
            "minidis_connected_clients {}",
            self.connected_clients()
        )
        .unwrap();

        write_header(
            &mut out,
            "minidis_connections_received_total",
            "Total number of accepted client connections.",
            "counter",
        );
        writeln!(
            out,
            "minidis_connections_received_total {}",
            self.connections_received()
        )
        .unwrap();

        #[cfg(feature = "full")]
        {
            write_header(
                &mut out,
                "minidis_expired_keys_total",
                "Total number of keys removed after expiration.",
                "counter",
            );
            writeln!(
                out,
                "minidis_expired_keys_total {}",
                self.expired_keys_total.load(Ordering::Relaxed)
            )
            .unwrap();
        }

        write_header(
            &mut out,
            "minidis_keys",
            "Number of keys in the keyspace.",
            "gauge",
        );
        writeln!(out, "minidis_keys {keys}").unwrap();

        write_header(
            &mut out,
            "minidis_aof_size_bytes",
            "Size of the append-only file in bytes.",
            "gauge",
        );
        writeln!(out, "minidis_aof_size_bytes {aof_size}").unwrap();

        write_header(
            &mut out,
            "minidis_uptime_seconds",
            "Number of seconds since the server started.",
            "gauge",
        );
        writeln!(
            out,
            "minidis_uptime_seconds {}",
            self.started_at.elapsed().as_secs()
        )
        .unwrap();

        write_header(
            &mut out,
            "minidis_commands_processed_total",
            "Total number of commands processed, by command.",
            "counter",
        );
        for (name, cnt) in Command::NAMES.iter().zip(&self.commands_processed_total) {
            writeln!(
                out,
                "minidis_commands_processed_total{{command=\"{}\"}} {}",
                name,
                cnt.load(Ordering::Relaxed),
            )
            .unwrap();
        }

        write_header(
            &mut out,
            "minidis_command_errors_total",
            "Total number of error replies, by error code.",
            "counter",
        );
        for (name, cnt) in CommandError::CODES.iter().zip(&self.command_errors_total) {
            writeln!(
                out,
                "minidis_command_errors_total{{code=\"{}\"}} {}",
                name,
                cnt.load(Ordering::Relaxed),
            )
            .unwrap();
        }
        writeln!(
            out,
            "minidis_command_errors_total{{code=\"other\"}} {}",
            self.command_errors_total[CommandError::CODES.len()].load(Ordering::Relaxed),
        )
        .unwrap();

        write_header(
            &mut out,
            "minidis_build_info",
            "Build information. The value is always 1.",
            "gauge",
        );
        writeln!(
            out,
            "minidis_build_info{{version=\"{}\",variant=\"{}\"}} 1",
            env!("CARGO_PKG_VERSION"),
            if cfg!(feature = "full") {
                "full"
            } else {
                "lite"
            }
        )
        .unwrap();

        out
    }
}

fn write_header(out: &mut String, name: &str, help: &str, kind: &str) {
    writeln!(out, "# HELP {name} {help}").unwrap();
    writeln!(out, "# TYPE {name} {kind}").unwrap();
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line<'a>(out: &'a str, prefix: &str) -> &'a str {
        out.lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("missing line: {prefix}"))
    }

    #[test]
    fn render_reports_counters_and_arguments() {
        let m = Metrics::new();
        m.client_connected();
        m.client_connected();
        m.client_disconnected();
        m.count_command(&Command::Ping { message: None });
        m.count_command(&Command::Ping { message: None });
        m.count_error("WRONGTYPE");
        m.count_error("BOGUS");

        let out = m.render(3, 42);

        assert_eq!(
            line(&out, "minidis_connected_clients "),
            "minidis_connected_clients 1"
        );
        assert_eq!(
            line(&out, "minidis_connections_received_total "),
            "minidis_connections_received_total 2"
        );
        assert_eq!(
            line(&out, "minidis_commands_processed_total{command=\"ping\"}"),
            "minidis_commands_processed_total{command=\"ping\"} 2"
        );
        assert_eq!(
            line(&out, "minidis_commands_processed_total{command=\"get\"}"),
            "minidis_commands_processed_total{command=\"get\"} 0"
        );
        assert_eq!(
            line(&out, "minidis_command_errors_total{code=\"WRONGTYPE\"}"),
            "minidis_command_errors_total{code=\"WRONGTYPE\"} 1"
        );
        assert_eq!(
            line(&out, "minidis_command_errors_total{code=\"other\"}"),
            "minidis_command_errors_total{code=\"other\"} 1"
        );
        assert_eq!(line(&out, "minidis_keys "), "minidis_keys 3");
        assert_eq!(
            line(&out, "minidis_aof_size_bytes "),
            "minidis_aof_size_bytes 42"
        );
    }

    #[test]
    fn render_emits_one_series_per_command_and_error_code() {
        let out = Metrics::new().render(0, 0);
        let commands = out
            .lines()
            .filter(|l| l.starts_with("minidis_commands_processed_total{"))
            .count();
        let errors = out
            .lines()
            .filter(|l| l.starts_with("minidis_command_errors_total{"))
            .count();
        assert_eq!(commands, Command::COUNT);
        assert_eq!(errors, CommandError::CODES.len() + 1);
    }

    #[test]
    fn render_declares_help_and_type_for_every_metric() {
        let out = Metrics::new().render(0, 0);
        let mut names: Vec<&str> = out
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| l.split(['{', ' ']).next().unwrap())
            .collect();
        names.dedup();
        for name in names {
            assert!(
                out.contains(&format!("# HELP {name} ")),
                "no HELP for {name}"
            );
            assert!(
                out.contains(&format!("# TYPE {name} counter\n"))
                    || out.contains(&format!("# TYPE {name} gauge\n")),
                "no TYPE for {name}"
            );
        }
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn render_reports_build_info() {
        let out = Metrics::new().render(0, 0);
        let variant = if cfg!(feature = "full") {
            "full"
        } else {
            "lite"
        };
        assert_eq!(
            line(&out, "minidis_build_info{"),
            format!(
                "minidis_build_info{{version=\"{}\",variant=\"{variant}\"}} 1",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn command_names_are_unique() {
        let mut names = Command::NAMES.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Command::COUNT);
    }
}
