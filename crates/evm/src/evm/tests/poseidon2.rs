// SPDX-License-Identifier: Apache-2.0
use super::*;
use alloy_primitives::{b256, TxKind};
use revm::DatabaseCommit;
use std::{fs, path::PathBuf};

/// Same localdev chain, contract inputs and verifier program in both arms.
/// Fresh DB per deployment. Only creation and successful page submissions count toward cost.
#[test]
#[ignore = "requires the external paged-verifier fixture"]
fn poseidon2_paged_replay() {
    let root = PathBuf::from(std::env::var_os("POSEIDON2_REPLAY_DIR").expect("fixture directory"));
    let sender = address!("f39fd6e51aad88f6f4ce6ab8827279cfffb92266");
    let mut genesis = LOCAL_DEV.genesis().clone();
    genesis
        .config
        .extra_fields
        .insert_value("poseidon2BabyBear16Time".into(), 0)
        .expect("timestamp");
    let chain = Arc::new(ArcChainSpec::from(genesis));
    for mode in ["control", "native"] {
        let mut evm = create_arc_evm(chain.clone(), create_db(&[(sender, 1_000_000_000)]));
        let mut nonce = 0u64;
        let mut register_sets = 0usize;
        let mut transact = |kind, data: Vec<u8>| {
            let r = evm
                .transact_one(TxEnv {
                    caller: sender,
                    kind,
                    data: data.into(),
                    nonce,
                    gas_limit: 1 << 24,
                    gas_price: 0,
                    chain_id: Some(chain.chain_id()),
                    ..Default::default()
                })
                .expect("valid transaction");
            nonce = nonce.checked_add(1).expect("test nonce");
            let state = evm.finalize();
            // ArcProof has four scalar storage slots (0..=3). Its remaining writes are registers.
            if let TxKind::Call(to) = kind
                && let Some(account) = state.get(&to)
            {
                let sets = account
                    .storage
                    .iter()
                    .filter(|(key, slot)| {
                        **key > U256::from(3)
                            && slot.original_value.is_zero()
                            && !slot.present_value.is_zero()
                    })
                    .count();
                register_sets = register_sets.checked_add(sets).expect("fixture count");
            }
            evm.inner.ctx.db_mut().commit(state);
            r
        };
        let creation = fs::read(root.join(format!("{mode}.create"))).expect("creation code");
        let deployment = transact(TxKind::Create, creation);
        let contract = TxKind::Call(deployment.created_address().expect("contract address"));
        let mut gas = vec![deployment.tx_gas_used()];
        for page in 0..357 {
            if page == 356 {
                let bad = transact(
                    contract,
                    fs::read(root.join("corrupt.call")).expect("corrupt witness"),
                );
                assert!(!bad.is_success());
                assert!(bad
                    .output()
                    .expect("verifier revert data")
                    .starts_with(&alloy_primitives::hex!("5e3fa051")));
            }
            let data = fs::read(root.join(format!("{page}.call"))).expect("page calldata");
            let r = transact(contract, data);
            assert!(r.is_success(), "{mode} page {page}: {r:?}");
            gas.push(r.tx_gas_used());
        }
        let get = transact(contract, alloy_primitives::hex!("34223216").to_vec());
        assert_eq!(
            get.output().expect("digest").as_ref(),
            b256!("63a2aac85471a5970ed178b01d5236ce5f9724a80802003cc4760cf801404b62").as_slice()
        );
        for (file, expected) in [("journal.call", 1u8), ("wrong-journal.call", 0)] {
            let r = transact(contract, fs::read(root.join(file)).expect("journal call"));
            assert!(r.is_success());
            assert_eq!(
                r.output().expect("ABI bool").as_ref(),
                U256::from(expected).to_be_bytes::<32>()
            );
        }
        fs::write(
            root.join(format!("{mode}.gas")),
            gas.iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .expect("gas trace");
        eprintln!(
            "{mode}: total gas {}, peak page gas {:?}, register initializations {register_sets}",
            gas.iter().sum::<u64>(),
            gas[1..].iter().max()
        );
    }
}
