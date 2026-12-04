# A native BabyBear Poseidon2 permutation for Arc

This experiment adds a stateless cryptographic primitive to Circle's Arc v0.9.0. An application supplies sixteen field elements and receives sixteen field elements. The native code has no proof parser, verifier key, recursion rules or guest-program dependency. Its only cryptographic dependencies are Plonky3 crates. The reference Solidity consumer in this experiment is a STARK verifier.

## Private-chain interface

Set `poseidon2BabyBear16Time` in a custom localdev genesis to the desired activation timestamp. All bundled schedules leave it disabled. The experimental address is `0x1800000000000000000000000000000000000008`. Use a raw 64-byte `STATICCALL`. Input and output each contain two big-endian EVM words. Each word packs eight 32-bit limbs starting at its least significant bits. The first word holds lanes 0–7 and the second holds lanes 8–15. Each limb must be less than 2,013,265,921. The permutation is Plonky3 0.4.3's `default_babybear_poseidon2_16`, including its exact round constants and linear layers. Applications choose their own sponge or compression construction. [Solidity interface](../contracts/src/poseidon2/Poseidon2BabyBear16.sol) · [Implementation and known-answer test](../crates/precompiles/src/poseidon2.rs)

A valid call costs **1,000 gas under an experimental tariff**. A 64-byte input pays that amount before checking canonical limbs. An invalid length incurs Arc's early-revert penalty. Consensus activation would require Circle to calibrate pricing on supported validator hardware and review the implementation. The primitive only receives calldata, gas and reservoir. It preserves the reservoir and uses zero state gas.

## End-to-end result

Both runs used fresh deployments in the same in-memory Arc localdev EVM. Both submitted the identical 357 authenticated verifier pages and archived 1,800-trade proof witness. The only source change to the Solidity verifier redirects its three permutation opcodes to the native implementation. Quartic field arithmetic, transcript construction, Merkle path logic, proof checks and storage persistence run in Solidity in both cases. The Solidity control reproduced all 358 archived Arc fork receipt gas figures exactly, including deployment.

| Deployment and 357 successful page submissions | Solidity | Native permutation |
| --- | ---: | ---: |
| Total gas | 2,617,718,410 | 1,403,303,533 |
| Deployment gas | 1,905,215 | 786,226 |
| Highest page gas | 11,545,678 | 10,805,557 |
| Fee at an assumed 20 gwei of USDC per gas | 52.35 USDC | 28.07 USDC |

The saving is **1,214,414,877 gas (46.39%)**. Both runs returned `63a2aac85471a5970ed178b01d5236ce5f9724a80802003cc4760cf801404b62`, accepted the original journal, rejected a one-byte journal change and reverted with `InvalidProof(uint256)` when a canonical witness byte changed on the final page. Diagnostic calls and the deliberately reverted transaction are excluded from the totals.

The authenticated program executes 14,728 permutations. At the experimental price their native execution charges sum to 14,728,000 gas. The paged verifier also imports 52,924 registers and exports 41,544 distinct registers across transaction boundaries. In each replay the EVM recorded 39,704 register slots changing from zero to nonzero. At the Osaka base charge of 20,000 gas per fresh storage write, these writes account for 794,080,000 gross execution gas before cold-access charges. Receipt gas also reflects transaction floors and refunds, so this accounting does not predict an equal reduction in receipts. Inspecting how to carry these intermediate values across transactions is the next experiment for the remaining cost.

## Reproduction

The primitive's known-answer, encoding, gas-boundary and activation tests run with the repository toolchain. The external settlement replay additionally needs the archived investigation directory, including `target/arc-pages`, the Solidity source in `verifier-poc/evm/src`, and `results/fixture/engine-1800.journal`. Its compiler pin is solc 0.8.36+commit.8a079791. No RPC endpoint, GPU, account funding or prover is needed.

```sh
cargo test --locked -p arc-precompiles -p arc-execution-config -p arc-evm --lib
python3 tools/poseidon2/prepare.py /tmp/poseidon-replay --investigation "$INVESTIGATION" --solc "$SOLC"
POSEIDON2_REPLAY_DIR=/tmp/poseidon-replay cargo test --locked -p arc-evm --lib poseidon2_paged_replay -- --ignored --nocapture
```

The test writes a gas trace for each arm to the fixture directory. The first line contains creation gas and the remaining lines correspond to pages 0–356. [Recorded traces](../tools/poseidon2/replay-results.json)
