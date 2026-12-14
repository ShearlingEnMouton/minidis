# minidis

[![codecov](https://codecov.io/gh/ShearlingEnMouton/minidis/graph/badge.svg)](https://codecov.io/gh/ShearlingEnMouton/minidis)

minidis is a small Redis-compatible server written in Rust. It speaks RESP2 and RESP3 over TCP, so `redis-cli` and common Redis client libraries can connect to it. See [Client compatibility](#client-compatibility). It is a learning project and implements a limited set of Redis commands, not all of them.

What it does:

- Stores strings, lists and hashes in memory
- Expires keys after a TTL (checked on access, plus a background cleanup)
- Saves writes to an append-only file (AOF) and replays it on startup
- Optionally requires a password, set with `REQUIREPASS`. See [Authentication](#authentication)
- Exposes Prometheus metrics over HTTP on a separate port. See [Metrics](#metrics)
- Ships as a Docker image and a Helm chart on GitHub Container Registry (GHCR)
- Comes in two builds: the full build (default) and a minimal lite build. See [Lite build](#lite-build)

## Supported commands

| Group | Commands |
| --- | --- |
| Connection | `PING [message]`, `ECHO message`, `AUTH [username] password`, `HELLO [protover [AUTH username password] [SETNAME clientname]]`, `CLIENT SETINFO attribute value` |
| Strings | `GET`, `SET key value [EX seconds \| PX milliseconds \| EXAT unix-seconds \| PXAT unix-milliseconds]`, `SETNX`, `MSET key value [key value ...]`, `MGET key [key ...]`, `APPEND`, `INCR`, `DECR`, `INCRBY key increment`, `DECRBY key decrement` |
| Keys | `DEL key [key ...]`, `EXISTS key [key ...]`, `TYPE`, `DBSIZE`, `KEYS pattern`, `SCAN cursor [MATCH pattern] [COUNT count]` |
| Expiry | `TTL`, `PTTL`, `EXPIRE`, `PEXPIRE`, `PEXPIREAT`, `PERSIST` |
| Lists | `LPUSH`, `RPUSH`, `LPOP`, `RPOP`, `LLEN`, `LRANGE` |
| Hashes | `HSET`, `HGET`, `HDEL`, `HLEN`, `HEXISTS`, `HGETALL` |
| Server | `INFO [section]`, `COMMAND`, `COMMAND DOCS`, `REWRITEAOF` |

Using a command on a key of the wrong type returns `WRONGTYPE`, like Redis does.

Integer arguments and the values read by the counter commands use the Redis integer format: an optional `-` followed by decimal digits, with no leading `+` and no leading zeros, within the 64-bit signed range. Values such as `+5`, `05` and `-0` return `ERR value is not an integer or out of range`.

The string commands follow Redis behavior:

- `MSET` and `SETNX` store values without a TTL. `MSET` replaces existing keys of any type in one step, so other clients never see a partial update.
- `APPEND`, `INCR`, `DECR`, `INCRBY` and `DECRBY` keep the TTL of an existing key. A missing key is created without a TTL, and the counter commands start from `0`.
- `INCR`, `DECR`, `INCRBY` and `DECRBY` accept values and amounts that fit in a 64-bit signed integer. Other values return `ERR value is not an integer or out of range`, and a result outside that range returns `ERR increment or decrement would overflow` (`ERR decrement would overflow` for `DECRBY key -9223372036854775808`, as in Redis). The value is left unchanged in both cases.
- `MGET` returns a null for keys that are missing or do not hold a string, instead of an error.
- `EXISTS` counts a key once per occurrence in the arguments, so `EXISTS a a` returns `2` when `a` exists.

`KEYS` and `SCAN` match keys against glob-style patterns. `*` matches any sequence of bytes, `?` matches one byte, `[abc]`, `[a-z]` and `[^abc]` match one byte from a set, and `\` makes the next byte literal. Matching is case-sensitive, and a `[` without a closing `]` extends to the end of the pattern.

- `KEYS` returns every matching key in a single reply. It reads all keys while holding the store lock, so it is meant for debugging and small data sets.
- `SCAN` reads the keys in steps. The first call uses cursor `0`, and each call returns the cursor for the next one. The iteration is complete when the returned cursor is `0`. Every key that exists for the whole iteration is returned at least once. Keys added or removed during the iteration may or may not be returned.
- `COUNT` (default `10`) is the number of keys examined per call, not the number returned. `MATCH` filters the examined keys, so a call can return no keys together with a non-zero cursor. Keys with the same hash are always returned by the same call, so a call can examine slightly more than `COUNT` keys.
- A cursor is a position in an ordering of the keys by hash. It is only valid until the server restarts. The ordering is kept in a second index next to the data, which stores each key name a second time.

`HELLO`, `INFO`, `COMMAND` and `CLIENT SETINFO` exist so that clients can complete their connection handshake. Apart from the counters in `INFO`, their replies are fixed or empty:

- `HELLO ... SETNAME clientname` is accepted, but the name is not stored.
- `INFO` has four sections, in this order: `server`, `clients`, `persistence` and `stats`. `INFO` without an argument returns all of them, and section names are case-insensitive. An unknown section returns an empty reply.
  - `server`: `minidis_version` and `redis_mode:standalone`
  - `clients`: `connected_clients`, the client connections currently open
  - `persistence`: always `loading:0`, because the server accepts connections only after the AOF has been replayed
  - `stats`: `total_connections_received` and `total_commands_processed`, counted since startup. A command is counted once it is recognized, including `INFO` itself; unknown commands and commands with the wrong number of arguments are not

  These counters are the same ones that the [Prometheus metrics](#metrics) expose.
- `COMMAND` returns an empty array and `COMMAND DOCS` returns an empty map.
- `CLIENT SETINFO` returns `OK` for any attribute and does not store the value.
- Other `CLIENT` and `COMMAND` subcommands are rejected as unknown commands.

Not supported:

- String commands not listed above, such as `INCRBYFLOAT`, `STRLEN`, `GETRANGE` and `GETSET`
- Options not listed above, such as `SET ... NX/XX/GET/KEEPTTL`, `EXPIRE ... NX/XX/GT/LT`, `SCAN ... TYPE`, and the count argument of `LPOP`/`RPOP`. `SET` and `SCAN` reply `ERR syntax error` to them, and the `EXPIRE` commands reply `ERR Unsupported option <option>`, as Redis does for an option it does not know
- ACL users other than `default`, replication, pub/sub, transactions, and multiple databases
- TLS. Passwords and data are sent in plain text
- A memory limit (`maxmemory`) and eviction. The data set grows until the process runs out of memory, so size the memory available to it accordingly

## Client compatibility

Every connection starts in RESP2. `HELLO 3` switches the connection to RESP3 and `HELLO 2` switches it back. The reply to `HELLO` is already encoded in the new protocol. `HELLO` without a version returns the same reply and keeps the current protocol. Any other version returns `-NOPROTO unsupported protocol version` and keeps the current protocol. The protocol is set per connection and does not affect other clients.

The reply to `HELLO` is a map with the following fields. In RESP2 it is sent as a flat array of keys and values.

| Field | Value |
| --- | --- |
| `server` | `minidis` |
| `version` | The minidis version |
| `proto` | `2` or `3`, the protocol of the connection |
| `id` | A number unique to the connection |
| `mode` | `standalone` |
| `role` | `master` |
| `modules` | An empty array |

Requests have the same format in both protocols. Only two kinds of replies differ:

| Reply | RESP2 | RESP3 |
| --- | --- | --- |
| Missing value, for example `GET` on a missing key | Null bulk string (`$-1`) | Null (`_`) |
| `HGETALL` | Flat array of fields and values (`*`) | Map (`%`) |

**Inline commands.** A request that does not start with `*` is read as an inline command: one line of text, as typed into `nc` or `telnet`. This is how Redis handles plain-text input:

```sh
printf 'SET greeting "hello world"\r\nGET greeting\r\n' | nc -q1 127.0.0.1 3131
```

- A line ends at `\n`. A `\r` right before it is removed.
- Arguments are separated by spaces and tabs. An empty line is ignored.
- Inside double quotes, spaces are kept and the escapes `\n`, `\r`, `\t`, `\b`, `\a`, `\xHH` (one byte in hex) and `\` followed by any other character are read. Inside single quotes, only `\'` is an escape. `""` and `''` are empty arguments.
- A quote that is not closed, or a closing quote followed directly by another character, returns `-ERR Protocol error: unbalanced quotes in request` and closes the connection.
- A line longer than 64 KiB without a `\n` returns `-ERR Protocol error: too big inline request` and closes the connection.

Inline and RESP requests can be mixed on the same connection. Write commands received inline are still stored in the AOF in RESP format. The AOF replay itself accepts only RESP, so a damaged record is never read as an inline command.

**Pipelining.** A client can send many requests without waiting for the replies. They are executed in order, and the replies to all requests read from the socket in one pass are written back together. Nagle's algorithm is disabled on client connections (`TCP_NODELAY`), as in Redis, so small replies are sent right away instead of waiting for the client's TCP acknowledgement.

The following client libraries were checked with their default settings:

| Client | Version | Commands sent on connect |
| --- | --- | --- |
| redis-py | 8.1.0 | `HELLO 3`, `CLIENT MAINT_NOTIFICATIONS`, `CLIENT SETINFO` |
| ioredis | 6.0.0 | `HELLO 3`, `CLIENT SETINFO`, `INFO` |

redis-py ignores the error returned for `CLIENT MAINT_NOTIFICATIONS`. ioredis sends `INFO` as a ready check and waits until `loading` is `0`.

In interactive mode, `redis-cli` sends `COMMAND DOCS`, `INFO SERVER` and `COMMAND` on connect. A single command, such as `redis-cli ping`, sends only that command.

`valkey-cli` 9.1.3 works the same way for single commands, `-3` (RESP3), `-r` (repeat), `--scan` and commands read from standard input. It authenticates with `-a`, `--user`/`--pass`, `VALKEYCLI_AUTH` or `REDISCLI_AUTH`. Some of its built-in tools need commands that minidis does not have:

| Mode | Result |
| --- | --- |
| `--latency` | Works |
| `--pipe` | Works. After the data it sends an empty line and an `ECHO` marker, and finishes when the marker comes back |
| `--bigkeys`, `--memkeys` | Fail, because they send `READONLY` first |
| `--stat` | Runs. The `clients`, `requests` and `connections` columns are correct; `keys` and `mem` are not, because `INFO` has no `keyspace` section or `used_memory` field and `CONFIG GET` is not supported |

## Authentication

Authentication is off by default. Setting `REQUIREPASS` to a non-empty value turns it on. An empty value leaves it off, as an empty `requirepass` does in Redis. The startup log reports whether authentication is enabled. The password itself is never logged.

The rules follow Redis with a single `default` user:

- A new connection starts unauthenticated. Until it authenticates, every command other than `AUTH` and `HELLO` returns `-NOAUTH Authentication required.` An unknown command or a wrong number of arguments still returns its own error, because Redis checks those first.
- `AUTH password` and `AUTH default password` authenticate the connection when the password matches. A wrong password or any other username returns `-WRONGPASS invalid username-password pair or user is disabled.`
- `HELLO protover AUTH username password` authenticates the connection and switches the protocol in one command. `HELLO` without `AUTH` on an unauthenticated connection returns a `-NOAUTH HELLO must be called with the client already authenticated ...` error. A `HELLO` that fails does not change the protocol.
- A failed `AUTH` does not log out a connection that is already authenticated.
- Authentication is per connection. Every new connection, including those of the Kubernetes probes, has to authenticate.

Without `REQUIREPASS`, every connection is authenticated from the start. `AUTH default <any password>` then returns `OK`, `AUTH password` returns `-ERR AUTH <password> called without any password configured for the default user ...`, and any other username returns `-WRONGPASS`, as in Redis.

The password is compared in constant time for passwords of the same length, so the reply time does not reveal how many leading bytes were correct. It can still reveal whether the length matches.

```sh
REQUIREPASS=s3cret AOF_PATH=./data/appendonly.aof cargo run --release
redis-cli -p 3131 -a s3cret --no-auth-warning ping
```

`redis-cli` can also read the password from the `REDISCLI_AUTH` environment variable, which keeps it out of the shell history and the process list. Client libraries take it as a connection option, for example `redis.Redis(port=3131, password="s3cret")` in redis-py. redis-py sends `HELLO 3 AUTH default <password>` with its default settings and `AUTH <password>` with `protocol=2`.

minidis has no TLS, so the password and all data cross the network in plain text. Authentication protects against accidental access on a trusted network. It does not protect traffic on an untrusted one.

## Lite build

The lite build is a minimal variant for deployments that only need a small string store. It supports `PING`, `GET`, `SET key value` without options, `DEL` and `DBSIZE`, plus the handshake commands `HELLO`, `INFO`, `COMMAND`, `COMMAND DOCS` and `CLIENT SETINFO`, so clients connect to it in the same way. `ECHO`, RESP3, inline commands and authentication (`AUTH`, `REQUIREPASS`) are available in both builds. Every other command is rejected as an unknown command, and `SET` with options replies `ERR syntax error`.

The list, hash and expiry code is removed at compile time, not filtered at runtime. It is behind the Cargo feature `full`, which is on by default. The lite build turns the feature off:

```sh
cargo build --release --no-default-features
```

The lite build keeps AOF persistence, so data survives a restart and a volume is still needed. It has no background cleanup, so `PURGE_LIMIT` and `PURGE_INTERVAL` are ignored. It also has no `REWRITEAOF`, so its AOF is never compacted.

The lite build loads an AOF written by the full build only if every record is a `SET` without expiry or a `DEL`. Otherwise startup fails with an error that names the unsupported command, and the file is left untouched. Switching from the full build to the lite build therefore requires an empty AOF or a new volume. Switching from the lite build to the full build always works.

## Quick start

Building requires Rust 1.85 or newer (the crate uses edition 2024). `redis-cli` is useful for trying the server out.

```sh
AOF_PATH=./data/appendonly.aof cargo run --release
```

The server listens on port 3131. In another terminal:

```sh
redis-cli -p 3131 set greeting hello EX 60
redis-cli -p 3131 get greeting
```

`AOF_PATH` has to be a path the server can write to. Missing parent directories are created.

## Configuration

All settings are environment variables.

| Variable | Default | Description |
| --- | --- | --- |
| `BIND_ADDR` | `0.0.0.0` | Address to listen on |
| `EXPOSE_PORT` | `3131` | Port to listen on |
| `METRICS_PORT` | `9131` | Port of the Prometheus metrics endpoint, on the same `BIND_ADDR`. See [Metrics](#metrics) |
| `LOG_LEVEL` | `INFO` | One of `ERR`, `WARN`, `INFO`, `DEBUG`, in any case |
| `PURGE_LIMIT` | `1000` | Most expired keys the background cleanup removes in one pass. Must be greater than 0. Full build only |
| `PURGE_INTERVAL` | `100` | Milliseconds between cleanup passes. Must be greater than 0. Full build only |
| `AOF_PATH` | `/data/appendonly.aof` | Location of the append-only file |
| `AOF_FSYNC` | `everysec` | `always`, `everysec` or `no`. See [Persistence](#persistence-aof) |
| `SHUTDOWN_TIMEOUT` | `10` | Seconds to wait for open client connections when shutting down. Must be greater than 0. See [Shutdown](#shutdown) |
| `MAX_CLIENTS` | `1000` | Most client connections open at the same time. Must be greater than 0. See [Connection limits](#connection-limits) |
| `IDLE_TIMEOUT` | `3600` | Seconds without data from a client after which its connection is closed. `0` disables the timeout. See [Connection limits](#connection-limits) |
| `REQUIREPASS` | empty | Password clients must send with `AUTH` or `HELLO ... AUTH`. Empty disables authentication. See [Authentication](#authentication) |

The server exits at startup if `LOG_LEVEL`, `AOF_FSYNC`, `SHUTDOWN_TIMEOUT`, `MAX_CLIENTS` or `IDLE_TIMEOUT` has an invalid value, and in the full build also if `PURGE_LIMIT` or `PURGE_INTERVAL` has one.

## Persistence (AOF)

Every write command that succeeds is appended to the AOF in RESP format. Reads are not logged. On startup the file is replayed to rebuild the data.

**Expiry times.** Relative TTLs are stored as absolute Unix timestamps. For example, `SET k v EX 60` is written as `SET k v PXAT <unix ms>`, and `EXPIRE` is written as `PEXPIREAT`. After a restart a key keeps its original deadline, and keys that expired while the server was down are not restored.

**Damaged files.** If the last record is incomplete (for example after a crash mid-write), it is cut off and a warning is logged. A corrupt record anywhere else makes startup fail, so data is never dropped silently.

**fsync policy.** `AOF_FSYNC` sets how often the file is flushed to disk:

| Value | Behavior |
| --- | --- |
| `always` | Flush after every write. Safest, slowest |
| `everysec` | Flush once per second from a background thread. Up to about one second of writes can be lost on a crash |
| `no` | Leave flushing to the operating system. Fastest |

**Compaction.** `REWRITEAOF` shrinks the file. It writes the current data as the shortest list of commands (`SET`, `RPUSH`, `HSET`, plus `PXAT`/`PEXPIREAT` for keys with a TTL) to a temporary file, then renames it over the old one. If anything fails, the old file stays untouched. Writes are blocked while it runs, and it only runs when `REWRITEAOF` is called. There is no automatic trigger yet.

**Compatibility.** The AOF format is part of the 1.x interface. Every 1.x release replays a file written by an earlier 1.x release of the same build. A file written by a newer release can contain commands that an older release does not support. In that case startup fails with an error that names the command, and the file is left untouched.

## Connection limits

**Maximum clients.** When `MAX_CLIENTS` connections are already open, a new connection receives `-ERR max number of clients reached` and is closed right away, as in Redis. The slot is freed when one of the open connections closes. Connections opened by the Kubernetes probes count as clients too, so a server that stays full also fails its liveness probe and is restarted after `livenessProbe.failureThreshold` failed checks.

**Idle timeout.** A connection that sends no data for `IDLE_TIMEOUT` seconds is closed without a reply. Every received chunk of data restarts the timer. Clients that keep a connection pool open, such as most Redis client libraries, usually reconnect on their own. Set `IDLE_TIMEOUT` to `0` to keep idle connections open, which is the Redis default.

## Shutdown

On `SIGTERM` or `SIGINT` the server shuts down in order:

1. It stops accepting new connections on the client port and the metrics port.
2. Idle connections are closed. A command that was already received is executed and answered first.
3. The background cleanup stops.
4. It waits up to `SHUTDOWN_TIMEOUT` seconds for the remaining connections to finish. Connections still open after that are closed without a reply.
5. The AOF is flushed to disk, and the process exits with status 0.

The signal handlers are installed before the AOF is replayed, so a signal received during a long replay is handled once the replay is done.

The server starts listening only after the replay, so clients and the Kubernetes readiness probe cannot connect until the data is loaded.

## Metrics

The server answers `GET /metrics` on `METRICS_PORT` (`9131` by default) with the Prometheus text format (`text/plain; version=0.0.4`). The endpoint is a minimal HTTP/1.1 handler: each connection serves one request and is then closed, and any other method or path returns `404 Not Found`. The server reads the request until the blank line that ends the headers, so a request that arrives in several TCP segments is handled like one sent in a single write. Requests whose headers exceed 8 KiB get `431 Request Header Fields Too Large`, and a connection that does not send a complete request within 5 seconds is closed without a reply. A request body is never read.

```sh
curl http://127.0.0.1:9131/metrics
```

| Metric | Type | Description |
| --- | --- | --- |
| `minidis_connected_clients` | gauge | Client connections currently open |
| `minidis_connections_received_total` | counter | Client connections accepted since startup |
| `minidis_commands_processed_total` | counter | Commands executed, with a `command` label such as `get` or `client\|setinfo`. Every command of the build is listed, including those with a value of 0 |
| `minidis_command_errors_total` | counter | Error replies, with a `code` label: `ERR`, `WRONGTYPE`, `NOAUTH`, `WRONGPASS`, `NOPROTO` or `other`. Protocol errors count as `ERR` |
| `minidis_expired_keys_total` | counter | Expired keys removed by the background cleanup. Full build only |
| `minidis_keys` | gauge | Keys in the data set, as returned by `DBSIZE` |
| `minidis_aof_size_bytes` | gauge | Size of the AOF on disk. `0` when the file cannot be read |
| `minidis_uptime_seconds` | gauge | Seconds since the server started |
| `minidis_build_info` | gauge | Always `1`. The `version` and `variant` (`full` or `lite`) labels describe the running binary |

Counters start at 0 on every start, including after a restart. Prometheus functions such as `rate()` and `increase()` handle these resets. Connections to the metrics port are not counted in `minidis_connected_clients` or `minidis_connections_received_total`, and they are not limited by `MAX_CLIENTS`.

The endpoint has no authentication, even when `REQUIREPASS` is set. It exposes counts and sizes but no keys or values. Restrict access to the port with a firewall or a Kubernetes NetworkPolicy when it must not be reachable by other clients.

A Prometheus scrape configuration for a server on the local host:

```yaml
scrape_configs:
  - job_name: minidis
    static_configs:
      - targets: ["127.0.0.1:9131"]
```

## Docker

The image is `ghcr.io/shearlingenmouton/minidis`. Available tags are listed on the [releases page](https://github.com/ShearlingEnMouton/minidis/releases). It is based on a distroless image and runs as a non-root user.

The image sets `AOF_PATH=/data/appendonly.aof`, and `/data` is owned by the non-root user. Mounting a volume there keeps the data:

```sh
docker run -d -p 3131:3131 -v minidis-data:/data ghcr.io/shearlingenmouton/minidis:<version>
```

Without a volume, the data is lost when the container is removed. To scrape the metrics from outside the container, also publish the metrics port with `-p 9131:9131`.

The lite build is published under the same name with a `-lite` suffix on the tag, for example `ghcr.io/shearlingenmouton/minidis:<version>-lite`. To build it locally, pass the Cargo flag as a build argument:

```sh
docker build --build-arg CARGO_FLAGS=--no-default-features -t minidis:lite .
```

## Kubernetes (Helm)

The chart is published as an OCI artifact:

```sh
helm install minidis oci://ghcr.io/shearlingenmouton/minidis-helm \
  --version <version> --namespace minidis --create-namespace
```

Main values:

| Value | Default | Description |
| --- | --- | --- |
| `image.repository` | `ghcr.io/shearlingenmouton/minidis` | Image to run. Another repository, such as a mirror, must use the same tag scheme: `<version>` for the full build and `<version>-lite` for the lite build |
| `image.tag` | chart `appVersion` | Image tag. When set, it is used as is and `variant` adds no suffix |
| `variant` | `full` | `full` or `lite`. `lite` selects the image tag `<appVersion>-lite`. Any other value makes the chart fail to render |
| `replicas` | `1` | Number of pods. Only `1` is accepted, because minidis is a single-node server. Any other value makes the chart fail to render |
| `logLevel` | `INFO` | Sets `LOG_LEVEL` |
| `metricsPort` | `9131` | Sets `METRICS_PORT`. The container port and the Service port named `metrics` use the same number. Must be an integer from 1 to 65535 |
| `purge.limit` | `1000` | Sets `PURGE_LIMIT`. Not set when `variant` is `lite` |
| `purge.interval` | `100` | Sets `PURGE_INTERVAL`. Not set when `variant` is `lite` |
| `aof.path` | `/data/appendonly.aof` | Sets `AOF_PATH` |
| `aof.fsync` | `everysec` | Sets `AOF_FSYNC`. Must be `always`, `everysec` or `no`, in lowercase. An unquoted `no` in a values file is read by YAML as `false` and is accepted as `no`. Any other value makes the chart fail to render |
| `shutdown.timeout` | `10` | Sets `SHUTDOWN_TIMEOUT` |
| `connectionLimit.maxClients` | `1000` | Sets `MAX_CLIENTS`. Must be an integer greater than 0 |
| `connectionLimit.idleTimeout` | `3600` | Sets `IDLE_TIMEOUT`. Must be an integer, 0 or greater |
| `auth.password` | empty | Password for `REQUIREPASS`. The chart stores it in a Secret named `<name>-secret`. Must be a string, so a password made only of digits needs `--set-string` or quotes in a values file. Empty disables authentication unless `auth.existingSecret` is set |
| `auth.existingSecret` | empty | Name of an existing Secret in the release namespace that holds the password. When set, the chart creates no Secret and ignores `auth.password` |
| `auth.existingSecretPasswordKey` | `password` | Key in `auth.existingSecret` that holds the password |
| `terminationGracePeriodSeconds` | `30` | Time Kubernetes waits before killing the pod. It is counted from the start of the `preStop` hook (`lifecycle.preStop.sleep.seconds`, 15 by default), so it must be larger than that sleep plus `shutdown.timeout` |
| `startupProbe.periodSeconds` | `5` | Seconds between startup checks |
| `startupProbe.failureThreshold` | `30` | Failed startup checks before the container is restarted. With `periodSeconds`, this gives the server 150 seconds by default to replay the AOF |
| `startupProbe.timeoutSeconds` | `5` | Time limit for one startup check |
| `livenessProbe.periodSeconds` | `5` | Seconds between liveness checks |
| `livenessProbe.failureThreshold` | `3` | Consecutive failed liveness checks before the container is restarted |
| `livenessProbe.timeoutSeconds` | `10` | Time limit for one liveness check |
| `pvc.storage` | `2Gi` | Size of the volume that holds the AOF |
| `resources` | requests `100m` CPU and `128Mi` memory, no limits | Container resources. The whole data set is kept in memory, so raise `resources.requests.memory` for large data sets. Set `resources=null` to send no requests |

The chart runs minidis as a StatefulSet with one replica. The client Service exposes two named ports: `resp` for clients and `metrics` for Prometheus. Besides the client Service, it creates a headless Service named `<name>-headless`, which the StatefulSet requires. The StatefulSet creates a `ReadWriteOnce` PersistentVolumeClaim from its claim template and mounts it at `/data`. The claim is named `minidis-data-<name>-sts-0`, which is `minidis-data-minidis-sts-0` by default. Kubernetes does not delete this claim when the StatefulSet is deleted, so `helm uninstall` keeps the data. To remove the data, delete the claim manually.

minidis is a single-node server and must not be scaled beyond one replica. Each additional replica would get its own volume and AOF, and the Service would spread clients across independent datasets.

**Authentication.** The password reaches the container as `REQUIREPASS` through a `secretKeyRef`, never through the ConfigMap. With `auth.password`, the value is still kept in the Helm release, so `auth.existingSecret` is the better choice when the password is managed elsewhere:

```sh
kubectl create secret generic minidis-auth --namespace minidis --from-literal=password='s3cret'
helm install minidis oci://ghcr.io/shearlingenmouton/minidis-helm \
  --version <version> --namespace minidis --create-namespace \
  --set auth.existingSecret=minidis-auth
```

Kubernetes reads the Secret only when the container starts. After the password changes, restart the pod, for example with `kubectl rollout restart statefulset/<name>-sts`.

`helm upgrade` without any `--set` or `-f` reuses the values of the previous release, so it does not turn authentication off. Pass `--reset-values` (or `--set auth.password=` with an empty value) to go back to the chart defaults.

The claim template cannot be changed on an existing StatefulSet, so changing `pvc.storage` after installation makes `helm upgrade` fail. To resize the volume, edit the PersistentVolumeClaim directly. This works only if its StorageClass allows volume expansion.

**Upgrading from 0.4.x or earlier.** Earlier charts ran a Deployment with a claim named `minidis-pvc`. An upgrade replaces the Deployment with the StatefulSet, which starts with a new, empty claim. The old claim is not deleted because it has the `helm.sh/resource-policy: keep` annotation, but the chart no longer uses it. To keep the data, scale the StatefulSet to zero, copy `appendonly.aof` from the old claim to the new one, then scale it back to one.

**Probes.** The startup and liveness probes run `minidis healthcheck` inside the container. In that mode the binary does not start a server. It connects to the address given by `BIND_ADDR` and `EXPOSE_PORT` (`127.0.0.1` when the server binds to `0.0.0.0`, `::1` for `::`), sends `AUTH` with `REQUIREPASS` first when it is set, then sends `PING`, and exits with status 0 if the reply is `PONG`. Otherwise it prints the error to stderr and exits with status 1. Kubernetes runs the liveness probe only after the startup probe has succeeded, so a long AOF replay is not mistaken for a stuck server. After that, the liveness probe restarts the container when the server stops answering. The readiness probe checks the TCP port, which opens only after the replay.

**Tested clusters.** The chart has been installed with its default values on k3s v1.36 and on GKE Autopilot (Kubernetes 1.36, region `europe-west9`, charts 0.6.0, 0.7.0-rc.4 and 1.0.0). On GKE the volume uses the default `standard-rwo` StorageClass, the AOF was replayed after Autopilot preempted and rescheduled the pod, and with `auth.password` set the probes passed and clients got `NOAUTH` until they authenticated. Autopilot also adds a `RuntimeDefault` seccomp profile and drops `NET_RAW`, which minidis does not need.

**Resources on GKE Autopilot.** Autopilot bills for the requested resources and fills in requests for containers that set none (500m CPU and 2 GiB of memory for the default compute class). The chart's default requests of `100m` CPU and `128Mi` memory are within the CPU-to-memory ratio of the default compute class. On clusters without bursting support, Autopilot raises them to its minimum of 250m CPU and 512 MiB. On the tested cluster, Autopilot kept the chart's requests and only added an `ephemeral-storage` request and limit of 1 GiB.

Because the claim is kept, changing `variant` from `full` to `lite` on an existing release reuses the old AOF. If that file holds commands the lite build does not support, the pod fails to start until the AOF is emptied or a new volume is used. See [Lite build](#lite-build).

## Versioning

minidis follows [Semantic Versioning](https://semver.org/). Starting with 1.0.0, the following are stable within a major version:

- The supported commands, their arguments and their replies, including error messages
- The environment variables and their defaults
- The AOF format, as described in [Persistence](#persistence-aof)
- The Helm chart values and their defaults

Minor releases can add commands, options, environment variables and chart values. Breaking changes to any of the items above require a new major version.

## Releases

Pushing a tag like `v1.2.0` or `v1.2.0-rc.1` runs the release workflow, which:

1. Checks that the tag without the leading `v` equals the `version` in `Cargo.toml`, and stops otherwise. The binary reports that version in `INFO`, `HELLO` and `minidis_build_info`, so `Cargo.toml` must be updated and committed before the tag is pushed
2. Builds the full and lite images from the same tag and pushes them to GHCR, tagged without the leading `v` (`1.2.0` and `1.2.0-lite`). `latest` is only ever given to the full image
3. Packages the Helm chart with the same version and pushes it to GHCR
4. Creates a GitHub Release, marked as a pre-release if the tag contains `-`

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md) for the branch and commit conventions and the checks a change must pass. Throughput measurements against Redis are in [BENCHMARK.md](BENCHMARK.md).

```sh
cargo build
cargo test
```

The lite build is checked with the same commands and `--no-default-features`:

```sh
cargo clippy --no-default-features --all-targets
cargo test --no-default-features
```

Tests that use lists, hashes or expiry only run in the full build, and tests for the lite behavior only run in the lite build.

Test coverage is measured with [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov) over both builds:

```sh
cargo llvm-cov clean --workspace
cargo llvm-cov --no-report
cargo llvm-cov --no-report --no-default-features
cargo llvm-cov report
```

Integration tests stop the server with `SIGTERM`, so the server process exits normally and its coverage data is recorded.

The repository ships a `pre-push` Git hook that runs `cargo fmt --check` and rejects the push if formatting differs. Enable it once per clone:

```sh
git config core.hooksPath .githooks
```

The CI workflow runs `cargo fmt --check`, then `cargo clippy` and `cargo test` for both the full and the lite build, on every push to `main` and on pull requests. The `chart` job runs `helm lint --strict` on the chart and checks that the `aof.fsync` value, given with `--set` or in a values file, reaches the container as `AOF_FSYNC`, checks the same for the `connectionLimit` values, checks that invalid values are rejected, and renders the `auth` values to check that the Secret is created only when needed, that `REQUIREPASS` refers to the right Secret and key, and that a numeric `auth.password` is rejected unless it is given with `--set-string`. A separate job measures coverage for both builds, shows the summary on the workflow run page, uploads the `lcov.info` report as an artifact, and sends it to [Codecov](https://codecov.io/gh/ShearlingEnMouton/minidis) using GitHub OIDC, so no upload token is stored in the repository. Dependabot checks the Cargo dependencies and the GitHub Actions versions weekly.

The CodeQL workflow scans the Rust code and the workflows on every push to `main`, on pull requests and once a week. Test code is left out: `#[cfg(test)]` modules are skipped by reading the crate with `cfg(test)` off, and the `tests/` directory is excluded in `.github/codeql/codeql-config.yml`. Tests use fixed passwords, which would otherwise be reported as hard-coded credentials.

| Path | Contents |
| --- | --- |
| `src/main.rs` | Startup, environment settings, client connections |
| `src/resp.rs` | Request reader (requests are the same in RESP2 and RESP3) |
| `src/command.rs`, `src/command/` | Command parsing, execution and replies |
| `src/store.rs` | In-memory store, expiry index, snapshots |
| `src/aof.rs` | AOF append, replay, fsync and rewrite |
| `src/logger/` | Log levels and output |
| `src/limits.rs` | Protocol size limits |
| `helm/minidis/` | Helm chart |
| `benchmarks/` | Benchmark script and raw results, see [BENCHMARK.md](BENCHMARK.md) |
| `.githooks/` | Git hooks |
| `.github/workflows/` | CI, CodeQL and release workflows |
| `.github/codeql/` | CodeQL configuration |
| `.github/dependabot.yml` | Dependabot configuration |
| `.github/ISSUE_TEMPLATE/`, `.github/pull_request_template.md` | Issue form and pull request template |

## Security

See [SECURITY.md](SECURITY.md) for supported versions and how to report a vulnerability.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at the licensee's option.

Unless explicitly stated otherwise, any contribution intentionally submitted for inclusion in this project, as defined in the Apache-2.0 license, is dual licensed as above, without any additional terms or conditions.
