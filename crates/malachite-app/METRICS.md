# Malachite App Metrics

This application exposes Prometheus metrics on the `/metrics` endpoint. The following is a list of key metrics and their descriptions.
Prometheus exports each Counter with `_total` appended to the name shown. For example, `arc_malachite_app_total_chain_bytes` is scraped as `arc_malachite_app_total_chain_bytes_total`.

## Metrics

### Application Metrics

- **`arc_malachite_app_block_time`** (Histogram)
  - **Description:** Interval between two blocks, in seconds.
  - **Buckets:** Provides a histogram of block intervals with exponential buckets from 0.01 to 2.0 seconds, plus tail buckets at 5, 10, 20, 30, 60, and 120 seconds.

- **`arc_malachite_app_block_finalize_time`** (Histogram)
  - **Description:** Time taken to finalize a block, in seconds.
  - **Buckets:** Provides a histogram of block finalization times with exponential buckets from 0.01 to 2.0 seconds, plus tail buckets at 5, 10, 20, 30, 60, and 120 seconds.

- **`arc_malachite_app_block_build_time`** (Histogram)
  - **Description:** Time taken by the proposer to build a block, in seconds.
  - **Buckets:** Provides a histogram of block build times with exponential buckets from 0.01 to 2.0 seconds, plus tail buckets at 5, 10, 20, 30, 60, and 120 seconds.

- **`arc_malachite_app_block_time_schedule_offset_seconds`** (Gauge)
  - **Description:** Time at the start of a height minus the scheduled time of its parent block, in seconds. A sustained large positive offset means the node is behind schedule.

- **`arc_malachite_app_block_transactions_count`** (Histogram)
  - **Description:** Number of transactions in each finalized block.
  - **Buckets:** Exponential buckets: 1, 2, 4, .. , 8192, 16384 (16K) transactions.

- **`arc_malachite_app_block_size_bytes`** (Histogram)
  - **Description:** Size of each finalized block in bytes.
  - **Buckets:** Exponential buckets from 1,000 to 1,048,576,000 bytes, doubling at each step.

- **`arc_malachite_app_block_gas_used`** (Histogram)
  - **Description:** Gas used in each finalized block.
  - **Buckets:** Exponential buckets from 1,000 to 32,768,000 gas, doubling at each step.

- **`arc_malachite_app_total_transactions_count`** (Counter)
  - **Description:** Total number of transactions finalized since the application started.

- **`arc_malachite_app_total_chain_bytes`** (Counter)
  - **Description:** Total size of all finalized block payloads in bytes since the application started.

- **`arc_malachite_app_validators_count`** (Gauge)
  - **Description:** Number of validators in the current validator set.

- **`arc_malachite_app_validators_total_voting_power`** (Gauge)
  - **Description:** Total voting power of the current validator set.

- **`arc_malachite_app_validator_voting_power`** (Gauge)
  - **Description:** Voting power of each validator.
  - **Labels:**
    - `address`: The validator's address.

- **`arc_malachite_app_consensus_params`** (Gauge)
  - **Description:** Current consensus parameters.
  - **Labels:**
    - `param`: The only label. It identifies the consensus parameter.
      - `timeout_propose`: Timeout for proposing a block (seconds)
      - `timeout_propose_delta`: By which amount the timeout for proposing a block can be increased (seconds)
      - `timeout_prevote`: Timeout for voting on a block (seconds)
      - `timeout_prevote_delta`: By which amount the timeout for voting on a block can be increased (seconds)
      - `timeout_precommit`: Timeout for committing a block (seconds)
      - `timeout_precommit_delta`: By which amount the timeout for committing a block can be increased (seconds)
      - `timeout_rebroadcast`: Timeout for rebroadcasting votes and round certificates (seconds)
      - `timeout_max`: Malachite timeout cap in seconds (clamps computed proposal/prevote/precommit/rebroadcast timeouts at higher rounds)
      - `target_block_time`: The target block time, or `0` if no target block time is set (seconds)

- **`arc_malachite_app_msg_process_time`** (Histogram)
  - **Description:** Time taken to process a message, in seconds.
  - **Labels:**
    - `msg`: The type of message being processed.
  - **Buckets:** Provides a histogram of message processing times with exponential buckets from 0.01 to 2.0 seconds.

- **`arc_malachite_app_engine_api_time`** (Histogram)
  - **Description:** Time taken for each Engine API call, in seconds.
  - **Labels:**
    - `api`: The Engine API method name.
  - **Buckets:** Provides a histogram of API call times with exponential buckets from 0.001 to 2.0 seconds.

- **`arc_malachite_app_rpc_request_time`** (Histogram)
  - **Description:** Time taken to serve RPC requests, in seconds.
  - **Labels:**
    - `endpoint`: The RPC endpoint path (`/commit`, `/health`, `/ready`, `/status`, …).
  - **Buckets:** Provides a histogram of RPC request times with exponential buckets from 0.001 to 2.0 seconds.

  The `app_request_*` metric names below intentionally render with `app_app` in
  Prometheus because the `arc_malachite_app` registry prefix is combined with
  the registered `app_request_*` metric names.

- **`arc_malachite_app_app_request_full_count`** (Counter)
  - **Description:** Number of app requests rejected because the app request channel was full.
  - **Labels:**
    - `request`: The app request type (`get_certificate`, `get_certificate_range`, …).

- **`arc_malachite_app_app_request_skipped_count`** (Counter)
  - **Description:** Number of app requests skipped because the caller dropped the reply before handling started.
  - **Labels:**
    - `request`: The app request type.

- **`arc_malachite_app_app_request_queue_time`** (Histogram)
  - **Description:** Time an app request spends waiting before its handler starts, in seconds.
  - **Labels:**
    - `request`: The app request type (`get_certificate`, `get_certificate_range`, …).
  - **Buckets:** Provides a histogram of app request queue times with exponential buckets from 0.001 to 2.0 seconds.

- **`arc_malachite_app_app_request_process_time`** (Histogram)
  - **Description:** Time taken to process app requests, in seconds.
  - **Labels:**
    - `request`: The app request type (`get_certificate`, `get_certificate_range`, …).
  - **Buckets:** Provides a histogram of app request processing times with exponential buckets from 0.001 to 2.0 seconds.

- **`arc_malachite_app_finalization_rejected`** (Gauge)
  - **Description:** `1` once the execution layer returned `INVALID` for an already-decided block. The node halts at that point; its metrics server keeps running, so the value latches and never returns to `0` within a process lifetime. Alert on the value itself rather than on a rate. A halt stops the consensus event loop, so `/health` fails from then on and a liveness probe may eventually restart the process, which clears the gauge and re-derives the same verdict.
  - **Note:** The other two ways finalizing can fail — `SYNCING`/`ACCEPTED`, and transport errors — deliberately have no metric. They exit the process within milliseconds, far inside any scrape interval, so a series for them would read as zero almost every time it was collected. They are observed through the restart they cause and the `class` field on the `Failed to finalize an already-decided block` log line.
  - **Not to be confused with** `arc_malachite_app_invalid_payloads_count{source="engine_reject"}`, which counts blocks the execution layer rejected while they were still *proposed*. The node votes nil and keeps running on those. This gauge covers a block consensus has already decided, which it cannot refuse.

- **`arc_malachite_app_consensus_round_missed`** (Counter)
  - **Description:** Number of consensus rounds that failed to decide before advancing to the next round.
  - **Labels:**
    - `proposer`: Address of the validator that was proposer for the missed round.

- **`arc_malachite_app_clock_skew_nil_vote_count`** (Counter)
  - **Description:** Number of vote-time nil-downgrade decisions taken because the proposer's header timestamp was more than 30 seconds ahead of local time, counted just before the value is handed to consensus. In rare cases the resulting prevote is not actually sent — the undecided-block store fails, or consensus drops the value at its per-(height, round) cap — so this is a near-upper bound on skew nil-prevotes rather than an exact tally. The block's persisted (execution-only) validity is untouched, so a value that later carries a commit certificate is still adopted via sync. It is zero in healthy operation; a rising count points at clock skew on this node or the proposer.
  - **Labels:**
    - `path`: Which path saw the proposal — `received_proposal_part` (live arrival) or `started_round` (buffered/early-arrival re-offered at round start).

- **`arc_malachite_app_proposed_timestamp_skew_seconds`** (Histogram)
  - **Description:** Seconds a proposed block's timestamp runs *ahead* of local time at the moment the proposal is first observed — `max(0, payload_timestamp - now)`. A proposer at or behind local time records 0, so the histogram measures the ahead direction only (the direction the skew gate acts on); how far *behind* a proposer runs is not distinguished. Recorded when proposal parts are received and when parts buffered for a future height or round are processed at round start; deliberately not recorded when a value arrives via sync, when a stored undecided block is re-validated, or when a re-proposal restreams a block already held as undecided, since those measure how long the block has been held rather than the proposer's clock.
  - **Labels:**
    - `proposer`: Address of the validator that proposed the block.
  - **Buckets:** 0, 1, 2, 3, 5, 10, 20, then one-second steps 25 through 32, then 45 and 60 seconds. A validator prevotes nil on a proposal more than 30 seconds ahead of local time (see `arc_malachite_app_clock_skew_nil_vote_count`), so the 25-32 range carries one-second resolution either side of that bound. Alert on bucket ratios, for example the share of observations exceeding 29s.
  - **Note:** observations are clamped to be non-negative, so `_sum` is an ordinary counter (this is what keeps the OpenMetrics exposition valid — a signed histogram with a negative `_sum` is rejected by scrapers). The clamp is deliberate: it drops the "how far behind" signal in exchange for a metric that ingests without a scrape-side filter.

- **`arc_malachite_app_sync_fell_behind_count`** (Counter)
  - **Description:** Number of times the node fell behind and transitioned from InSync to CatchingUp.

- **`arc_malachite_app_value_admission_refused_count`** (Counter)
  - **Description:** Number of proposed values skipped before validation because the consensus cap for that height and round would exclude them.
  - **Labels:**
    - `source`: `received_proposal_part` for parts received during the current round, or `started_round_pending` for pending parts assembled when their round starts.

- **`arc_malachite_app_pending_proposal_parts_count`** (Gauge)
  - **Description:** Number of pending proposal parts waiting to be processed at a future height or round.

- **`arc_malachite_app_proposal_part_stream_limit_count`** (Counter)
  - **Description:** Number of proposal part stream limit events.
  - **Labels:**
    - `reason`: The limit that was reached.
      - `per_peer_evict`: Streams evicted because a peer reached its stream limit.
      - `global_evict`: Streams evicted due to the global limit.
      - `age_evict`: Streams evicted after exceeding the maximum age.
      - `beyond_window`: Parts dropped because their height was above the pending proposal window.

- **`arc_malachite_app_http_open_connections`** (Gauge)
  - **Description:** Number of accepted connections each consensus-layer HTTP server currently holds. A connection is counted from the moment it is accepted until it closes, whether the client disconnects, the header read timeout expires, the connection reaches its maximum lifetime, or the server stops. While a series equals the connection limit (256), the server is saturated and new connections wait in the TCP backlog. See [Server Limits](./README.md#server-limits).
  - **Labels:**
    - `server`: `rpc` (the REST API) or `metrics` (this endpoint).

- **`arc_malachite_app_version_info`** (Info)
  - **Description:** Version information for the consensus layer.
  - **Labels:**
    - `version`: Version string in format "v0.2.0-rc1 (3ecc9383)" combining git tag and short commit hash.
    - `git_commit`: Full git commit hash (40 characters).

See the [telemetry README](src/telemetry/README.md) for the `arc_malachite_app_telemetry_*` metrics.

### Database Metrics

- **`arc_malachite_app_db_size`** (Gauge)
  - **Description:** Size of the database in bytes.

- **`arc_malachite_app_db_write_bytes`** (Counter)
  - **Description:** Amount of data written to the database in bytes.

- **`arc_malachite_app_db_read_bytes`** (Counter)
  - **Description:** Amount of data read from the database in bytes.

- **`arc_malachite_app_db_key_read_bytes`** (Counter)
  - **Description:** Amount of key data read from the database in bytes.

- **`arc_malachite_app_db_read_count`** (Counter)
  - **Description:** Total number of reads from the database.

- **`arc_malachite_app_db_write_count`** (Counter)
  - **Description:** Total number of writes to the database.

- **`arc_malachite_app_db_delete_count`** (Counter)
  - **Description:** Total number of deletions from the database.

- **`arc_malachite_app_db_read_time`** (Histogram)
  - **Description:** Time taken to read bytes from the database in seconds.
  - **Buckets:** Provides a histogram of read times with exponential buckets from 0.001 to 0.512 seconds.

- **`arc_malachite_app_db_write_time`** (Histogram)
  - **Description:** Time taken to write bytes to the database in seconds.
  - **Buckets:** Provides a histogram of write times with exponential buckets from 0.001 to 0.512 seconds.

- **`arc_malachite_app_db_delete_time`** (Histogram)
  - **Description:** Time taken to delete bytes from the database in seconds.
  - **Buckets:** Provides a histogram of delete times with exponential buckets from 0.001 to 0.512 seconds.

### Remote Signer Metrics

- **`arc_remote_signer_sign_requests_count`** (Counter)
  - **Description:** Total number of sign requests received.
- **`arc_remote_signer_sign_request_errors`** (Counter)
  - **Description:** Total number of sign request errors.
- **`arc_remote_signer_sign_request_retries`** (Counter)
  - **Description:** Total number of sign request retries.
- **`arc_remote_signer_sign_request_latency_total`** (Histogram)
  - **Description:** Latency of sign requests in seconds (including retries).
  - **Buckets:** Provides a histogram of latency distributions with exponential buckets from 1ms to 10s.
- **`arc_remote_signer_sign_request_latency_single`** (Histogram)
  - **Description:** Latency of sign requests in seconds (excluding retries).
  - **Buckets:** Provides a histogram of latency distributions with exponential buckets from 1ms to 10s.
- **`arc_remote_signer_signer_healthy`** (Gauge)
  - **Description:** Remote signer health as observed by the client, with `1` for healthy (including watermark refusals) and `0` for unhealthy.
- **`arc_remote_signer_sign_requests_by_kind`** (Counter)
  - **Description:** Number of remote sign requests by message kind for either signing protocol version.
  - **Labels:**
    - `kind`: `prevote`, `precommit`, `proposal`, `proposal_parts`, `validator_proof`, or `telemetry`.
- **`arc_remote_signer_watermark_violations`** (Counter)
  - **Description:** With `--signing.protocol-version=v2`, counts sign requests refused for conflicting with a stored message of the same kind, height, and round or for breaking vote order.
- **`arc_remote_signer_watermark_stale_refusals`** (Counter)
  - **Description:** With `--signing.protocol-version=v2`, counts sign requests refused because they are below the stored watermark.
- **`arc_remote_signer_watermark_other_replica_signed_refusals`** (Counter)
  - **Description:** With `--signing.protocol-version=v2`, counts sign requests refused because another replica already signed at the same height or higher.


### Jemalloc Memory Metrics (Unix systems)

- **`arc_malachite_app_jemalloc_active`** (Gauge)
  - **Description:** Total number of bytes in active pages allocated by the application.

- **`arc_malachite_app_jemalloc_allocated`** (Gauge)
  - **Description:** Total number of bytes allocated by the application.

- **`arc_malachite_app_jemalloc_mapped`** (Gauge)
  - **Description:** Total number of bytes in active extents mapped by the allocator.

- **`arc_malachite_app_jemalloc_metadata`** (Gauge)
  - **Description:** Total number of bytes dedicated to jemalloc metadata.

- **`arc_malachite_app_jemalloc_resident`** (Gauge)
  - **Description:** Total number of bytes in physically resident data pages mapped by the allocator.

- **`arc_malachite_app_jemalloc_retained`** (Gauge)
  - **Description:** Total number of bytes in virtual memory mappings that were retained rather than being returned to the operating system.

### IO And Stats Metrics (Linux only)

- **`arc_malachite_app_io_rchar`** (Gauge)
  - **Description:** Characters read.

- **`arc_malachite_app_io_wchar`** (Gauge)
  - **Description:** Characters written.

- **`arc_malachite_app_io_syscr`** (Gauge)
  - **Description:** Read syscalls.

- **`arc_malachite_app_io_syscw`** (Gauge)
  - **Description:** Write syscalls.

- **`arc_malachite_app_io_read_bytes`** (Gauge)
  - **Description:** Bytes read.

- **`arc_malachite_app_io_write_bytes`** (Gauge)
  - **Description:** Bytes written.

- **`arc_malachite_app_io_cancelled_write_bytes`** (Gauge)
  - **Description:** Cancelled write bytes.

- **`arc_malachite_app_process_cpu_seconds_total`** (Gauge)
  - **Description:** Total user and system CPU time spent in seconds.

- **`arc_malachite_app_process_open_fds`** (Gauge)
  - **Description:** Number of open file descriptors.

- **`arc_malachite_app_process_threads`** (Gauge)
  - **Description:** Number of OS threads in the process.

## Feature Requirements

### Platform Support
- **Jemalloc Metrics**: Available on Unix systems
- **IO And Stats Metrics**: Available on Linux only
