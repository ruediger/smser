# smser

`smser` is a tool and server to send and receive SMS messages using a Huawei E3372 USB modem on Linux. It is designed to run on a Raspberry Pi and includes features like a REST API, Prometheus metrics, and rate limiting. It is mostly implemented using Gemini CLI and Claude Code under human supervision.

GitHub Repo: https://github.com/ruediger/smser

[![Rust](https://github.com/ruediger/smser/actions/workflows/rust.yml/badge.svg)](https://github.com/ruediger/smser/actions/workflows/rust.yml)

## Warning

There is no authentication if you run this in server mode. Anyone with access to the server can read and send SMS!

The Huawei E3372 USB modem uses a web based interface without TLS support. All communication with it is in plain text, but should stay within the local host/modem.

Also the code is mostly written by AI (Gemini CLI using Gemini 2.5 and 3.0 models, as well as Claude Code 4.5).

## Features

*   **CLI Tool**: Send and receive SMS directly from the command line.
*   **REST API Server**: Expose SMS capabilities via a web API.
*   **Prometheus Metrics**: Export metrics for monitoring (sent SMS counts, rate limits, HTTP requests).
*   **Rate Limiting**: Configurable hourly and daily limits to prevent spam or over-usage.
*   **Status Page**: Simple HTML dashboard to view modem status and usage.
*   **Cross-Platform**: Easy cross-compilation for ARM64 (Raspberry Pi).

## Hardware Requirements

*   Huawei E3372 USB LTE Modem (HiLink mode).
*   Tested on Linux hosts (e.g., Raspberry Pi 4/5) running Debian/Raspbian.

## Installation

### Building from Source

Ensure you have Rust installed (via [rustup](https://rustup.rs/)).

```bash
cargo build --release
./target/release/smser --help
```

### Cross-Compilation for Raspberry Pi (ARM64)

To build for a Raspberry Pi 5 (running 64-bit OS) from an x86_64 host:

1.  Add the target:
    ```bash
    rustup target add aarch64-unknown-linux-gnu
    ```
2.  Build:
    ```bash
    cargo build --release --target aarch64-unknown-linux-gnu
    ```
    *Note: The server uses `aws-lc-rs` for TLS, for its post-quantum key exchange (X25519MLKEM768). Its C code needs a C cross-compiler for the target. The binary may need a newer glibc than the Pi has; [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) avoids both problems, for example with `cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.36`.*

3.  Deploy to the Pi:
    ```bash
    scp target/aarch64-unknown-linux-gnu/release/smser user@your-pi:/usr/local/bin/
    ```

### Cargo Features

The project has optional features that can be enabled or disabled at build time:

| Feature | Default | Description |
|---------|---------|-------------|
| `modem` | Yes | Direct communication with Huawei E3372 modem |
| `server` | Yes | Web server with REST API (requires `modem`) |
| `alertmanager` | Yes | Prometheus AlertManager webhook handler (requires `server`) |

**Build variants:**
```bash
cargo build --release                      # Full build (modem + server + alertmanager)
cargo build --release --no-default-features  # Client-only build
```

**Client-only mode:** When built without the `modem` feature, the binary can only communicate with a remote smser server. This is useful for machines that don't have the modem attached. The `--remote-url` argument becomes required.

```bash
# Build client-only binary
cargo build --release --no-default-features

# Usage (--remote-url is required)
./smser --remote-url http://smser-server:8080 send --to +441234567890 --message "Hello!"
./smser --remote-url http://smser-server:8080 receive
```

## Usage

### Command Line Interface

**Send an SMS:**
```bash
smser send --to +441234567890 --message "Hello from smser!"
```

**Receive SMS:**
```bash
smser receive --count 5
```

**Remote Mode (talk to another smser server):**
```bash
smser --remote-url http://smser-server:8080 receive --count 5
smser --remote-url http://smser-server:8080 send --to +441234567890 --message "Hello!"
```

While a server is running, send through it with `--remote-url`, not directly to the modem. The modem reports only its latest send, and `smser` keeps sends apart only within one process, so two programs sending at once can get each other's result.

**Exit codes:**

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | Failure. For `send`, the message did not go out |
| 2 | Invalid flags or configuration |
| 3 | Unconfirmed: the message may have been sent. Never retry this automatically, it could arrive twice. Also used for a 502, 503 or 504 from a proxy in front of the server |

With `--remote-url`, a 502 means failure only if it carries the header `x-smser-result: not-sent`. Older servers do not send that header, so upgrade the server too, or their send failures exit with 3 instead of 1.

**Start the Server:**
```bash
smser serve --port 8080
```

### Server Mode

When running in server mode (`smser serve`), the following endpoints are available:

*   **`POST /send-sms`**: Send a message.
    *   Body: `{"to": "+123...", "message": "Content"}`
    *   Returns 200 with `"status": "success"` if the modem reported the message as sent, or `"status": "unconfirmed"` if it is not known whether the message was sent. Do not retry an unconfirmed message automatically: it may have been sent.
    *   Returns 400 for an empty number or message, 429 over the rate limit, and 5xx if the message was not sent. All of these carry the header `x-smser-result: not-sent`. A 5xx without it comes from a proxy, and the message may have been sent.
*   **`GET /get-sms`**: Retrieve messages.
    *   Params: `count` (default 20), `box_type` (default LocalInbox).
*   **`GET /metrics`**: Prometheus metrics endpoint.
*   **`GET /status`**: HTML status dashboard.
*   **`GET /flags`**: Every flag with its effective value and source (command line, env var, default). `?format=json` for JSON. Phone numbers and the balance request text are hidden unless `--log-sensitive` is on.
*   **`GET /health`**: Liveness check, returns `OK` whenever the server is up. Independent of the modem.
*   **`GET /health/modem`**: `200` when the SIM is ready and registered on a network, `503` with the reason otherwise. Served from the background probe (every 5 minutes), not a live query.
*   **`POST /alertmanager`**: Prometheus Alert Manager [webhook handler](https://prometheus.io/docs/alerting/latest/configuration/#webhook_config).
    *   Accepts standard Alert Manager JSON.
    *   Formats and sends alerts as SMS to the number configured via `--alert-to`.
*   **`POST /alertmanager/:name`**: Named alert receiver endpoint.
    *   Routes alerts to different phone numbers based on receiver name.
    *   Configured via `--alert-receiver name:phone_number` (repeatable).

#### Configuration & Logging

*   **Logging**: Controlled via `RUST_LOG` environment variable.
    ```bash
    RUST_LOG=info smser serve --alert-to +441234567890 --hourly-limit 50 --daily-limit 500
    ```
*   **Rate Limits**: Configurable via `--hourly-limit` (default 100) and `--daily-limit` (default 1000).
    They count requests, not the SMS segments a long message is billed as. Usage is kept in memory, so a restart resets it. Scheduled balance requests are exempt.
*   **SMS Polling**: Enable periodic polling of the modem inbox with `--poll-interval` (seconds). Set to `0` to disable (default `300`).

#### TLS Configuration

The server supports TLS for secure HTTPS connections:

```bash
smser serve --port 443 --tls-cert /path/to/cert.pem --tls-key /path/to/key.pem
```

When TLS is enabled, you can optionally start an HTTP redirect server on a separate port:

```bash
smser serve --port 443 --tls-cert cert.pem --tls-key key.pem \
  --http-redirect-port 80 --redirect-host myserver.example.com
```

This redirects all HTTP requests on port 80 to HTTPS on port 443. `--redirect-host` is required and should match your TLS certificate. The certificate and key must be given together.

#### Per-Client Rate Limiting

You can configure individual rate limits for specific clients. This is useful when different scripts or services need their own quotas.

```bash
# Server with per-client limits
smser serve --hourly-limit 100 --daily-limit 1000 \
  --client-limit networkfailover:5:20 \
  --client-limit monitoring:10:50

# Client identifies itself when sending
smser send --to +441234567890 --message "Network failed over" --client networkfailover
```

Via the API, include the `client` field in the request:
```json
{"to": "+441234567890", "message": "Hello", "client": "networkfailover"}
```

**Notes:**
- Named clients count against both their own limit AND the global limit
- Unknown clients (no `--client`) use only global limits
- AlertManager webhook automatically uses client name "alertmanager"

#### AlertManager Named Receivers

You can route different alerts to different phone numbers by defining named receivers. Each receiver creates a `/alertmanager/:name` endpoint that sends SMS to a specific phone number.

```bash
smser serve \
  --alert-to "+441234567890" \
  --alert-receiver oncall:+441234567890 \
  --alert-receiver management:+449876543210
```

This creates the following endpoints:
- `POST /alertmanager` — sends to the default `--alert-to` number
- `POST /alertmanager/oncall` — sends to +441234567890
- `POST /alertmanager/management` — sends to +449876543210

On the AlertManager side, configure multiple receivers with different webhook URLs:

```yaml
receivers:
  - name: sms-oncall
    webhook_configs:
      - url: http://smser:5566/alertmanager/oncall
  - name: sms-management
    webhook_configs:
      - url: http://smser:5566/alertmanager/management

route:
  receiver: sms-oncall
  routes:
    - match:
        severity: critical
      receiver: sms-management
```

Named receivers use `alertmanager:<name>` as their rate-limit client name, so you can set per-receiver limits:

```bash
smser serve \
  --alert-receiver oncall:+441234567890 \
  --client-limit alertmanager:oncall:10:100
```

## Monitoring

The `/metrics` endpoint exports the following Prometheus metrics:
*   `smser_sms_sent_total`: SMS the modem reported as sent. The network took them; delivery to the phone is not checked.
*   `smser_sms_failed_total`: Messages that could not be sent. Failures the modem reports are retried first; a missing session or a rejected message is not. Alert on this through something other than SMS.
*   `smser_sms_unconfirmed_total`: Messages handed to the modem without a result that clearly belongs to them, or whose handover got no usable reply. Not retried, because that could send them twice.
*   `smser_sms_retries_total`: Extra send attempts after the modem reported a failure, whatever came of them.
*   `smser_sms_stored`: Number of messages in the modem's inbox, updated by SMS polling.
*   `smser_sms_country_total`: Total SMS sent by calling code, such as `+44`. `unknown` for numbers in national form.
*   `smser_http_requests_total`: HTTP request counts by endpoint.
*   `smser_hourly_usage` / `smser_daily_usage`: Current global usage.
*   `smser_hourly_limit` / `smser_daily_limit`: Configured global limits.
*   `smser_client_hourly_usage{client="X"}` / `smser_client_daily_usage{client="X"}`: Per-client usage.
*   `smser_client_hourly_limit{client="X"}` / `smser_client_daily_limit{client="X"}`: Per-client limits.
*   `smser_modem_reachable`: Whether the modem HTTP API answered the last health probe.
*   `smser_modem_sim_ready`: Whether the SIM is unlocked and usable.
*   `smser_modem_sim_state`: Raw SIM state code (257 ready, 255 no SIM, 260 PIN required, 261 PUK required).
*   `smser_modem_signal_bars`: Signal strength 0-5. Zero means not registered on a network.
*   `smser_modem_last_probe_timestamp_seconds`: When the modem was last probed.
*   `smser_version_info`: Version and git commit. A `-dirty` suffix means the binary
    was built from a modified working tree.
*   `smser_account_balance{provider,currency}`: Account balance parsed from provider SMS.
*   `smser_account_balance_timestamp_seconds`: Date of the reply the balance came from.
*   `smser_balance_requests_sent_total`: Scheduled balance requests sent.
*   `smser_balance_replies_parsed_total`: Balance values successfully parsed.
*   `smser_balance_parse_failures_total`: Messages from the balance sender that did not match the pattern. Each message counts once.

The modem metrics are probed on a timer independent of SMS traffic. That is
deliberate: sends only happen when an alert fires, which can be weeks apart, so
without an independent probe a modem that has silently stopped working is only
discovered at the moment it is needed.

### Account balance

Prepaid providers often report the balance only over SMS, and running out of
credit kills the alerting path *silently* — the webhook is still accepted and
smser still returns success. See the `--balance-*` flags; omitting
`--balance-request-to` gives passive operation, which costs nothing. After a
restart, the next request waits until the last reply in the inbox is
`--balance-interval-days` old, so restarts normally do not cost extra messages.
If it finds no usable reply, for example because the inbox cannot be read or the
reply was deleted, it sends a request 60 seconds after the start.

> **The balance timestamp is the reply's own date, with up to an hour of skew.**
>
> `smser_account_balance_timestamp_seconds` carries the date of the provider
> message the figure came from, not the moment smser read it. That matters
> because the inbox is re-parsed on every poll: stamping it with the read time
> would let a restart reset the staleness clock and make a week-old balance look
> seconds old.
>
> The modem reports `YYYY-MM-DD HH:MM:SS` in its own local time with no offset,
> and smser treats it as UTC. On a host not running UTC that is a skew of up to
> an hour, and the sign flips with daylight saving. This is deliberate: the only
> consumer is a staleness check with a nine-day threshold, where an hour is
> 0.5%. Resolving it properly needs the host's UTC offset, and
> `UtcOffset::current_local_offset()` fails by design in a multi-threaded
> process on Unix — the workarounds are more fragile than the error they remove.
>
> **Do not compare this metric against wall-clock time to the minute.**

A balance is recorded only when the reply's date differs from the one already
seen, so re-parsing the same inbox does not refresh the timestamp. An
unparseable reply leaves the gauge at its last good value and increments
`smser_balance_parse_failures_total` — reporting zero for a message that could
not be read is how a false low-credit alert happens.

## Deployment

`deploy/` contains **examples**, not a working configuration — adjust them for
your host:

| File | Purpose |
|------|---------|
| `deploy/smser.service` | systemd unit. Shows a dedicated service user, optional TLS, and where secrets should live |
| `deploy/smserprom.yml` | Prometheus alert rules for the rate limits |
| `deploy/smserprom_test.yml` | promtool tests for those rules — `promtool test rules deploy/smserprom_test.yml` |

**Keep secrets out of the unit file.** `SMSER_ALERT_TO` is the number alerts are
sent to; set it on the host with `sudo systemctl edit smser`, which writes a
drop-in override that is not version controlled.

If the service serves TLS, it needs to read the private key — add its user to
whichever group owns the key (commonly `ssl-cert`) rather than running it as
root.

## License

MIT OR Apache-2.0
