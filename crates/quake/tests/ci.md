# Quake CI smoke test

<!-- md-exec: abort_on_fail, print_command_output -->

> [!NOTE] Executable documentation
>
> The code snippets in this file are executed and validated by `scripts/md-exec.py`.

This test verifies a CI-safe Quake lifecycle end-to-end: manifest parsing,
`setup`, image availability, `start`, `wait`, `test`, `rpc`, `logs`, `valset`,
perturbations, upgrade containers, and `clean`.

## Prepare for deployment

Verify the Docker images are available
```sh {empty_output}
$ docker image inspect arc_execution:latest arc_consensus:latest >/dev/null
```

### Create a temporary manifest file with four validators and one full node
```sh {empty_output}
$ export MANIFEST=/tmp/quake-test-ci.toml
$ cat > $MANIFEST << 'EOF'
image_cl_upgrade = "arc_consensus:latest"
image_el_upgrade = "arc_execution:latest"

el.config.arc.builder.deadline = 300
el.config.trusted_peers = ["ALL_NODES"]
el.config.trusted_only = true
el.config.http.api = ["eth", "net", "web3"]

[node_groups]
CORE_VALIDATORS = ["validator1", "validator2", "validator3", "validator4"]
RPC_NODES = ["full1"]

[nodes.validator1]
region = "us-east-2"
subnets = ["default"]
remote_signer = 1
cl_persistent_peers = ["CORE_VALIDATORS"]
cl_gossipsub.explicit_peering = true
el.config.engine.persistence_threshold = 32
el.config.engine.persistence_backpressure_threshold = 64

[nodes.validator2]
region = "us-west-2"
subnets = ["default"]
cl_persistent_peers = ["CORE_VALIDATORS"]
cl_gossipsub.mesh_prioritization = true

[nodes.validator3]
region = "eu-central-1"
subnets = ["default"]
cl_persistent_peers = ["CORE_VALIDATORS"]

[nodes.validator4]
region = "eu-west-1"
subnets = ["edge", "default"]
start_at = 3
cl_persistent_peers = ["CORE_VALIDATORS"]

[nodes.full1]
region = "ap-northeast-1"
subnets = ["edge", "default"]
cl_persistent_peers = ["CORE_VALIDATORS"]
cl_persistent_peers_only = true
el.config.trusted_peers = ["CORE_VALIDATORS"]
el.config.arc.builder.deadline = 500
EOF
```

Validate remote-signer manifest parsing
```sh
$ ./target/debug/quake -f $MANIFEST test health:stability --dry-run
...health:stability
```

### Disable manifest fields that are validated above but brittle in local Docker
```sh {empty_output}
$ sed -i.bak -e '/^remote_signer = 1$/d' -e '/^start_at = 3$/d' $MANIFEST
```

<details>
<summary>Clean up any previous testnet state</summary>

```sh
$ ./target/debug/quake -f $MANIFEST clean --all
...✅ Testnet cleaned
```
</details>

## Setup
```sh
$ ./target/debug/quake setup --force --num-extra-accounts 4 --extra-account-balance 1000 --block-gas-limit 30000000
...✅ Testnet setup completed...
```

Verify testnet files were created
```sh
$ for p in .quake/quake-test-ci/compose.yaml .quake/quake-test-ci/arc_builders.yaml .quake/quake-test-ci/nodes.json .quake/quake-test-ci/assets/genesis.json .quake/quake-test-ci/assets/entrypoint_cl.sh .quake/quake-test-ci/assets/entrypoint_el.sh .quake/quake-test-ci/validator1/reth/nodekey .quake/quake-test-ci/validator1/malachite/config/priv_validator_key.json .quake/quake-test-ci/validator2/reth/nodekey .quake/quake-test-ci/validator2/malachite/config/priv_validator_key.json .quake/quake-test-ci/validator3/reth/nodekey .quake/quake-test-ci/validator3/malachite/config/priv_validator_key.json .quake/quake-test-ci/validator4/reth/nodekey .quake/quake-test-ci/validator4/malachite/config/priv_validator_key.json .quake/quake-test-ci/full1/reth/nodekey .quake/quake-test-ci/full1/malachite/config/priv_validator_key.json .quake/monitoring/compose.yaml .quake/monitoring/prometheus.yml; do [ -e "$p" ] || echo "MISSING $p"; done; echo "all files present"
all files present
```

## Start the testnet
```sh {timeout=300}
$ ./target/debug/quake -v start
...✅ Testnet started...
```

### Wait for initial block production
```sh
$ ./target/debug/quake wait height 5 validator1 full1 --timeout 60
...✅ Nodes have reached height 5...
$ ./target/debug/quake wait sync full1 --timeout 60 --max-retries 5
...✅ Nodes have finished syncing...
$ ./target/debug/quake wait rounds --consecutive 2 --timeout 60
...Consensus rounds settled: 2 consecutive blocks at round 0...
```

Verify monitoring services are running
```sh
$ docker ps --format '{{.Names}}' | grep -E '^prometheus|^grafana' | sort
grafana
prometheus
```

### Run a basic Quake health test
```sh
$ ./target/debug/quake test health:stability --set warmup_s=0 --set duration_s=10
...✅ All tests passed
```

## Query the testnet

### Show testnet info
```sh
$ ./target/debug/quake info
...* Nodes, container ports, and follow info...
```

### Show current block heights
```sh
$ ./target/debug/quake info heights -n 1
...validator1...
```

### Query execution RPC through a node group
```sh
$ ./target/debug/quake rpc el eth_blockNumber RPC_NODES --format raw --timeout 10s --retries 2
...0x...
```

### Query consensus RPC through a node group
```sh
$ ./target/debug/quake rpc cl /status CORE_VALIDATORS --format table --timeout 10s --retries 2
...NODE...RESULT...
```

### List available RPC endpoints
```sh
$ ./target/debug/quake rpc list
...Consensus Layer...Execution Layer...
```

### Read container logs
```sh {empty_output}
$ ./target/debug/quake logs full1_el >/tmp/quake-ci-full1-el.log 2>&1
```

## Send transaction load
```sh {timeout=30}
$ ./target/debug/quake load -t 5 -r 100 --targets validator1
...Total sent...
```

## Update the validator set
```sh
$ ./target/debug/quake valset validator1:30 validator2:40
...✅ Voting power updated...
...✅ Voting power updated...
```

```sh
$ ./target/debug/quake wait height 7 validator1 validator2 --timeout 60
...✅ Nodes have reached height 7...
```

Validate the new voting power took effect
```sh {timeout=30}
$ for i in $(seq 1 20); do ok=$(./target/debug/quake rpc cl /status validator1 --format raw --timeout 10s --retries 2 2>/dev/null | jq '[.validator_set.validators[].voting_power] as $p | (($p | map(select(. == 30)) | length) == 1) and (($p | map(select(. == 40)) | length) == 1)'); [ "$ok" = "true" ] && { echo "voting power updated"; break; }; sleep 1; done
voting power updated
```

## Perturb nodes

### Disconnect and reconnect a node
```sh {timeout=120}
$ ./target/debug/quake perturb disconnect full1 --time-off 500ms
...✅ Perturbation applied...
```

Verify the perturbed node is healthy
```sh
$ ./target/debug/quake rpc el eth_blockNumber full1 --format raw --timeout 10s --retries 2
...0x...
$ ./target/debug/quake rpc cl /status full1 --format table --timeout 10s --retries 2
...NODE...RESULT...
```

### Pause and unpause a node
```sh {timeout=120}
$ ./target/debug/quake perturb pause full1 --time-off 500ms
...✅ Perturbation applied...
```

Verify the perturbed node is healthy
```sh
$ ./target/debug/quake rpc el eth_blockNumber full1 --format raw --timeout 10s --retries 2
...0x...
$ ./target/debug/quake rpc cl /status full1 --format table --timeout 10s --retries 2
...NODE...RESULT...
```

### Kill and restart a node
```sh {timeout=120}
$ ./target/debug/quake perturb kill full1 --time-off 500ms
...✅ Perturbation applied...
```

Verify the perturbed node is healthy
```sh
$ ./target/debug/quake rpc el eth_blockNumber full1 --format raw --timeout 10s --retries 2
...0x...
$ ./target/debug/quake rpc cl /status full1 --format table --timeout 10s --retries 2
...NODE...RESULT...
```

### Restart a node
```sh {timeout=120}
$ ./target/debug/quake perturb restart full1
...✅ Perturbation applied...
```

Verify the perturbed node is healthy
```sh
$ ./target/debug/quake rpc el eth_blockNumber full1 --format raw --timeout 10s --retries 2
...0x...
$ ./target/debug/quake rpc cl /status full1 --format table --timeout 10s --retries 2
...NODE...RESULT...
```

### Upgrade a node
```sh {timeout=120}
$ ./target/debug/quake perturb upgrade full1 --time-off 500ms
...✅ Perturbation applied...
```

Verify the upgraded containers are running
```sh
$ docker ps --format '{{.Names}}' | grep '^full1_' | sort
full1_cl_u
full1_el_u
```

### Wait after perturbations
```sh
$ ./target/debug/quake wait height 8 validator1 validator2 validator3 validator4 --timeout 60
...✅ Nodes have reached height 8...
$ ./target/debug/quake wait height 8 full1 --timeout 60
...✅ Nodes have reached height 8...
```


## Stop one node
```sh
$ ./target/debug/quake stop full1
...✅ Testnet stopped containers=full1
```

## Stop all nodes
```sh {timeout=300}
$ ./target/debug/quake stop
...✅ Testnet stopped...
```

## Start one node
```sh
$ ./target/debug/quake start full1
...✅ Testnet started...
```

## Start all nodes
```sh {timeout=300}
$ ./target/debug/quake start
...✅ Testnet started...
```

### Wait for block production
```sh
$ ./target/debug/quake wait height 9 validator1 validator2 validator3 validator4 --timeout 60
...✅ Nodes have reached height 9...
$ ./target/debug/quake wait height 9 full1 --timeout 60
...✅ Nodes have reached height 9...
```

## Path 1: stop → clean (explicit stop then clean while stopped)

### Stop all nodes
```sh {timeout=300}
$ ./target/debug/quake stop
...✅ Testnet stopped...
```

### Clean from stopped state
```sh {timeout=120}
$ ./target/debug/quake -v clean --all
...✅ Testnet cleaned
```

CI-only workaround: remove Docker-owned bind mounts left behind by Quake's
best-effort cleanup. `arc_execution:latest` runs its dev-runtime entrypoint as
root (no `USER` directive, unlike the release image), so container-created
files under `.quake` end up root-owned and the runner user cannot remove them.
Removing as root is safe here: Quake's own teardown has already brought the
containers down via the still-present compose file, so nothing is still
writing to these paths and the compose file is no longer needed this call.
```sh {empty_output}
$ docker run --rm --user 0:0 -v "$PWD/.quake:/quake" --entrypoint sh arc_execution:latest -c 'rm -rf /quake/quake-test-ci /quake/monitoring' || true
```

Verify testnet and monitoring directories were removed
```sh {empty_output}
$ ls -d .quake/quake-test-ci .quake/monitoring 2>/dev/null
```

## Path 2: start after clean (implicit setup)
`start` detects no config and calls `setup` automatically.
```sh {timeout=300}
$ ./target/debug/quake -v start
...✅ Testnet started...
```

### Wait for initial block production
```sh
$ ./target/debug/quake wait height 3 validator1 validator2 validator3 validator4 --timeout 60
...✅ Nodes have reached height 3...
$ ./target/debug/quake wait height 3 full1 --timeout 60
...✅ Nodes have reached height 3...
```

## Path 3: restart from running state
`restart` is equivalent to `clean` followed by `start`, both from a running testnet.
Apply a CI-only workaround before `restart`, because it performs cleanup
internally before starting again.
```sh {empty_output}
$ docker run --rm --user 0:0 -v "$PWD/.quake:/quake" --entrypoint sh arc_execution:latest -c 'chmod -R a+rwX /quake/quake-test-ci /quake/monitoring 2>/dev/null || true' || true
```

```sh {timeout=300}
$ ./target/debug/quake -v restart --all --monitoring=false --force
...✅ Testnet started...
```

### Wait for initial block production
```sh
$ ./target/debug/quake wait height 3 validator1 validator2 validator3 validator4 --timeout 60
...✅ Nodes have reached height 3...
$ ./target/debug/quake wait height 3 full1 --timeout 60
...✅ Nodes have reached height 3...
```

## Path 4: clean from running state (implicit stop)
`clean` calls `stop` automatically when the testnet is still running.
```sh {timeout=120}
$ ./target/debug/quake -v clean --all
...✅ Testnet cleaned
```

CI-only workaround: remove Docker-owned bind mounts left behind by Quake's
best-effort cleanup (see Path 1).
```sh {empty_output}
$ docker run --rm --user 0:0 -v "$PWD/.quake:/quake" --entrypoint sh arc_execution:latest -c 'rm -rf /quake/quake-test-ci /quake/monitoring' || true
```

Verify testnet and monitoring directories were removed
```sh {empty_output}
$ ls -d .quake/quake-test-ci .quake/monitoring 2>/dev/null
```
