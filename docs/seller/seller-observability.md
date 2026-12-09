# Seller metrics

Seller metrics are opt-in and independent of `RUST_LOG`. Only `dexdo seller`
starts the metrics provider. This configuration exports metrics over OTLP/gRPC;
it does not export logs or traces. Telemetry reads the balances of active seller notes and publishes
observations from the seller. It spends no funds. Keep transaction and contract IDs in local logs.

For a manual deployment, put the following in the seller's `.env` (read by
`server.sh` and its supervisord `run` entry point):

```sh
OTEL_METRICS_EXPORTER=otlp
OTEL_EXPORTER_OTLP_METRICS_PROTOCOL=grpc
OTEL_EXPORTER_OTLP_METRICS_ENDPOINT=http://127.0.0.1:4317
OTEL_SERVICE_NAME=dexdo-seller
OTEL_RESOURCE_ATTRIBUTES='service.namespace=west,service.instance.id=seller-west'
```

Manual deployments must set a unique, stable, nonsecret instance ID for each
seller, including sellers serving the same model. Do not put addresses, API keys, prompts,
outputs, requests or per-deal identifiers in resource attributes. Set
`OTEL_METRICS_EXPORTER=none` to disable metrics. An invalid enabled configuration
fails before trading starts; collector unavailability must not stop inference.

The exporter accepts metric-specific endpoint, protocol, headers and timeout
variables, falling back to the corresponding `OTEL_EXPORTER_OTLP_*` variables.
Only `grpc` is supported. Endpoints must be HTTP(S) origins without userinfo,
query, fragment or a non-root path. The default endpoint is
`http://localhost:4317`.
`OTEL_METRIC_EXPORT_INTERVAL` defaults to 15000 milliseconds;
`OTEL_EXPORTER_OTLP_METRICS_TIMEOUT` defaults to 5000 milliseconds. HTTPS uses native system certificate roots. Custom CA/client certificate
variables are not supported in this stage. HTTP should be limited to a trusted
local connection.

Optional authentication belongs in the protected `secrets/upstream.env`, which
`server.sh` exports before launching the seller:

```sh
OTEL_EXPORTER_OTLP_METRICS_HEADERS='authorization=Bearer%20REPLACE_WITH_TOKEN'
```

Store the real value with mode 0600. The example is a placeholder, not a token.
Restart through the existing controlled seller lifecycle to apply changes;
editing `.env` alone does not reconfigure a running process.

## Ansible

```yaml
seller_gateway_metrics_exporter: otlp
seller_gateway_metrics_endpoint: http://127.0.0.1:4317
seller_gateway_metrics_service_name: dexdo-seller
seller_gateway_metrics_service_namespace: west
seller_gateway_metrics_resource_attributes: service.namespace=west,service.instance.id=seller-west
# Optional overrides; empty values leave defaults in the CLI:
# seller_gateway_metrics_export_interval_ms: 15000
# seller_gateway_metrics_export_timeout_ms: 5000
```

Put `seller_gateway_metrics_headers` in an Ansible Vault file if authentication
is needed. The role writes it into the existing 0600 `secrets/upstream.env`, not
supervisord's world-readable program config. Secret and `.env` rendering suppress
Ansible logs and diffs. Ansible sets two resource attributes, the same two a
buyer's launching service sets: `service.namespace`, by default the inventory
host name (`seller_gateway_metrics_service_namespace`), and `service.instance.id`,
the supervisord program name (normally `dexdo-seller-<inventory alias>`). In
Prometheus they become `job` (`<service.namespace>/<service.name>`) and
`instance`. Explicit resource attributes override that default; preserve a
unique `service.instance.id` when overriding, and coordinate names across
inventories feeding the same Collector.

## Minimal Collector

Use an OpenTelemetry Collector distribution with the OTLP receiver, batch
processor and Prometheus exporter. This example exposes only a local receiver
and local Prometheus endpoint. A remote scraper needs deliberate network access
controls before changing the bind address.

```yaml
receivers:
  otlp:
    protocols:
      grpc:
        endpoint: 127.0.0.1:4317
processors:
  batch: {}
exporters:
  prometheus:
    endpoint: 127.0.0.1:8889
    resource_to_telemetry_conversion:
      enabled: true
service:
  pipelines:
    metrics:
      receivers: [otlp]
      processors: [batch]
      exporters: [prometheus]
```

Configure Prometheus to scrape `127.0.0.1:8889` on the Collector host. Preserve
`service_instance_id`, `role`, `network` and model labels when aggregating. OTLP
metric names and Prometheus names can differ through unit and counter suffixes;
verify the receiver's exposed names before installing alerts.

## Interpretation

A live process, a passing upstream probe and a live executable offer are
separate facts. Historical `placed` state does not prove an offer remains on the
book. A failed chain read is unknown, not proof of a vacant book or zero balance.
A watcher stopping does not prove cancellation. Health success also expires;
last-success timestamps must be interpreted with observation freshness.

Upstream HTTP attempts include retries; request completion counts a logical
request once. Buyer cancellation is distinct from provider failure and successful
completion. TTFT refers to the first output token, not receipt of response headers
or a usage-only event. Missing stream termination is an error. Mock inference
must remain distinguishable from a real provider.

Internal per-contract state can be aggregated per model, but contract, order,
transaction and request IDs must never become metric labels. Stalled probe or
usage state is not necessarily an incident: a buyer may purchase capacity and
never submit inference. Alerts should route operators to logs rather than change
money or trading policy automatically.

## Metric inventory

Names below are OTLP instrument names. Counters are cumulative; histograms use
seconds. `role=seller`, `network`, `service.name`, `service.version` and configured stable resource
attributes identify the process. `model` is a configured model identity, never a
prompt or a request-provided label. Series do not contain per-contract IDs.

| Instrument | Kind / unit | Additional attributes and meaning |
|---|---|---|
| `dexdo.seller.heartbeat` | gauge / s | Unix timestamp at collection; no model label |
| `dexdo.seller.health.checks` | counter / no unit | `model`, `component`, `outcome`; completed checks |
| `dexdo.seller.health.duration` | histogram / s | Same attributes; elapsed check time. Not recorded for `component=gateway_task`, a status flag read |
| `dexdo.seller.health.last_check` | gauge / s | `model`, `component`; Oldest Unix observation timestamp across watched deals |
| `dexdo.seller.health.last_success` | gauge / s | `model`, `component`; Oldest success timestamp across watched deals; zero before every deal has succeeded |
| `dexdo.seller.health.status` | gauge / no unit | `model`, `component`, `state=pass\|fail\|unknown`; active state has value 1 |
| `dexdo.seller.uptime.status` | gauge / no unit | `model`, `component=gateway\|upstream`, `state=unknown\|pass\|fail\|timeout\|throttled`; independent process/upstream availability, even without an active deal |
| `dexdo.seller.uptime.last_check` | gauge / s | `model`, `component`; Unix timestamp of latest independent uptime check |
| `dexdo.seller.uptime.last_success` | gauge / s | `model`, `component`; Unix timestamp of latest successful uptime check; zero before success |
| `dexdo.seller.offer.executable` | gauge / 1 | `model`; count of freshly observed executable asks |
| `dexdo.seller.offer.remaining_ticks` | gauge / 1 | `model`; sum of remaining ticks in those asks |
| `dexdo.seller.offer.listed` | gauge / 1 | `model`; 1 listed, 0 authoritatively absent, NaN when listing state is unknown |
| `dexdo.seller.offer.unknown` | gauge / 1 | `model`; asks without a fresh authoritative observation |
| `dexdo.seller.offer.recovery_age` | gauge / s | `model`; oldest unresolved recovery age |
| `dexdo.seller.external.call.errors` | counter / no unit | `model`, `operation`; failed external operations; blockchain retries have no attempt limit or error-code exclusions |
| `dexdo.seller.offer.events` | counter / no unit | `model`, `outcome`; lifecycle transitions |
| `dexdo.seller.upstream.requests` | counter / no unit | `model`, `purpose`, `backend`, `outcome`, `error_class`; logical terminal outcomes |
| `dexdo.seller.upstream.requests.active` | gauge / no unit | `model`, `purpose`; number of active upstream requests |
| `dexdo.seller.upstream.attempts` | counter / no unit | `model`, `purpose`, `backend`, `status_class=started`; HTTP attempts |
| `dexdo.seller.upstream.responses` | counter / no unit | `model`, `purpose`, `backend`, `status_class`, `status_code`; received HTTP responses |
| `dexdo.seller.telemetry.export_failures` | cumulative observable counter / no unit | Exporter failure observations; visible after a successful export |
| `dexdo.seller.upstream.duration` | histogram / s | Same attributes as requests; logical request duration |
| `dexdo.seller.upstream.time_to_first_token` | histogram / s | `model`, `purpose`, `backend`; recorded only when output is delivered |
| `dexdo.seller.upstream.time_per_output_token` | histogram / s | `model`, `purpose`, `backend`; average interval after the first output token |
| `dexdo.seller.upstream.input_tokens` | counter / tokens | `model`, `purpose=inference`, `backend`; input token usage reported by the adapter |
| `dexdo.seller.upstream.output_tokens` | counter / tokens | `model`, `purpose=inference`, `backend`; output token usage reported by the adapter |
| `dexdo.seller.billable_ticks` | counter / no OTLP unit (value is ticks) | `model`, `purpose=inference`, `backend`; tokens accepted by authoritative gateway billing after grant and shared-budget limits, divided by canonical `TICK_SIZE` |
| `dexdo.seller.deals.in_progress` | gauge / no unit | `model`; matched deals not yet confirmed terminal |
| `dexdo.seller.contract.call.errors` | counter | Failed contract calls, by `model`, `error.type`, `contract` and `method` |
| `dexdo.seller.note.balance` | gauge / SHELL | Trading and gas balances of active seller notes. Labels are the pool position (`note`) and `pocket=trading\|gas`. |

Use `purpose=inference` to separate buyer traffic from readiness probes
(`purpose=probe`). `backend=mock|openai|anthropic` separates simulated and real adapters. The
attempt and response counters are separate: a failed connection has an attempt
but no HTTP response. Export failure/recovery emits a generic local diagnostic
without endpoint or headers; while the Collector is unreachable, its failure
counter cannot reach that same Collector.
Health data of a watched deal older than the canonical freshness window
(120 seconds) becomes unknown. A matched ask is an end state: once the last
watched deal of a model is sold, its offer series report `0` executable and
`0` unknown, and its health series keep their last result without aging. Before any observation, absent series also mean unknown. A nonzero
`offer.unknown` makes executable-count and remaining-tick samples `NaN` for that
model. This explicitly invalidates the previous value in cumulative OTLP readers;
unavailable knowledge is never a numeric zero. Gate alerts on unknown
even if your backend retains an earlier gauge sample. The `deals.in_progress` gauge only counts
matched seller deals. The `note.balance` series reports separate trading and gas
balances for active seller notes. A failed read or a previously active note with
no remaining deal produces `NaN`.

## Alert examples

These examples assume the Collector's conventional Prometheus translation
(dots to underscores, `_seconds` for seconds, `_total` for counters). Confirm
actual names at the scrape endpoint and adjust if your translation settings
use different suffixes. Resource attribute `service.instance.id` becomes
`service_instance_id` when resource conversion is enabled.

```promql
# Missing or stale seller heartbeat (target label must match your own scrape).
absent_over_time(dexdo_seller_heartbeat_seconds{service_instance_id="seller-west"}[2m])
or time() - dexdo_seller_heartbeat_seconds{service_instance_id="seller-west"} > 120

# Upstream probe failed, excluding unknown/stale data.
dexdo_seller_uptime_status{component="upstream",state="fail"} == 1

# Model probe passed, all offer observations known, and no executable offer.
(dexdo_seller_offer_executable == 0)
and on(service_instance_id,model) (dexdo_seller_offer_unknown == 0)
and on(service_instance_id,model)
  (dexdo_seller_uptime_status{component="upstream",state="pass"} == 1)

# Recovery unresolved for five minutes (example operational policy).
dexdo_seller_offer_recovery_age_seconds > 300
```

Use an alert `for` duration appropriate for your export/scrape cadence to avoid
paging on one transient observation. Collector or scraper failure can suppress
all model series, so missing heartbeat must be monitored independently.
Use the trading and gas pockets separately when alerting on note balances.
Investigate an unresolved offer in seller logs and verify the current balances
with `dexdo note balance`. The balance gauge identifies a note by its position
in the pool and carries no per-deal bond amount.
