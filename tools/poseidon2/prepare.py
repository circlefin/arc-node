"""Prepare identical archived proof pages and two verifier deployments for an in-memory Arc replay."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess


def word(value):
    return value.to_bytes(32, "big")


def blob(value):
    return word(len(value)) + value + bytes(-len(value) % 32)


def step_data(following, code, witness):
    first = blob(code)
    return (
        bytes.fromhex("47fbadb9" + following)
        + word(96)
        + word(96 + len(first))
        + first
        + blob(witness)
    )


ARC = Path(__file__).resolve().parents[2]
GOLDEN = "55571e3665022989e8d1d96a36c4eeb92ee47d9f580e055417488823d5d83bcd"


def compile_contract(solc, solidity_dir, accelerated):
    sources = {
        f"src/{name}.sol": {"content": (solidity_dir / f"{name}.sol").read_text()}
        for name in ("ArcProof", "ArcArithmetic")
    }
    if accelerated:
        wrapper = "src/Poseidon2BabyBear16.sol"
        sources[wrapper] = {
            "content": (
                ARC / "contracts/src/poseidon2/Poseidon2BabyBear16.sol"
            ).read_text()
        }
        src = sources["src/ArcProof.sol"]["content"]
        sources["src/ArcProof.sol"]["content"] = src.replace(
            "contract ArcProof {",
            'import {Poseidon2BabyBear16 as P} from "./Poseidon2BabyBear16.sol";\ncontract ArcProof {',
        ).replace("A.perm(", "P.permute(")
    req = {
        "language": "Solidity",
        "sources": sources,
        "settings": {
            "evmVersion": "osaka",
            "viaIR": True,
            "optimizer": {"enabled": True, "runs": 200},
            "outputSelection": {"*": {"*": ["evm.bytecode.object"]}},
        },
    }
    out = json.loads(
        subprocess.check_output(
            [solc, "--standard-json"], input=json.dumps(req).encode()
        )
    )
    if "contracts" not in out:
        raise ValueError(out.get("errors"))
    return bytes.fromhex(
        out["contracts"]["src/ArcProof.sol"]["ArcProof"]["evm"]["bytecode"]["object"]
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--solc", default="solc")
    parser.add_argument(
        "--investigation",
        type=Path,
        required=True,
        help="local checkout containing the archived proof pages, journal and Solidity verifier",
    )
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    pages = args.investigation / "target/arc-pages"
    manifest = json.loads((pages / "manifest.json").read_bytes())
    root = bytes.fromhex(manifest["programRoot"])
    for name in ("control", "native"):
        creation = (
            compile_contract(
                args.solc, args.investigation / "verifier-poc/evm/src", name == "native"
            )
            + root
        )
        if name == "control" and hashlib.sha256(creation).hexdigest() != GOLDEN:
            raise ValueError("control deployment differs from the measured fork replay")
        (args.output / f"{name}.create").write_bytes(creation)
    link = root
    for i, row in enumerate(manifest["pages"]):
        code = (pages / f"{i}.code").read_bytes()
        witness = (pages / f"{i}.witness").read_bytes()
        if hashlib.sha256(bytes.fromhex(row["next"]) + code).digest() != link:
            raise ValueError(f"page {i} authentication mismatch")
        link = bytes.fromhex(row["next"])
        (args.output / f"{i}.call").write_bytes(step_data(row["next"], code, witness))
        if i == 356:
            bad = bytearray(witness)
            bad[3] ^= 1
            (args.output / "corrupt.call").write_bytes(
                step_data(row["next"], code, bad)
            )
    if len(manifest["pages"]) != 357 or any(link):
        raise ValueError("unexpected program")
    journal = (args.investigation / "results/fixture/engine-1800.journal").read_bytes()
    for name, j in [
        ("journal", journal),
        ("wrong-journal", bytes([journal[0] ^ 1]) + journal[1:]),
    ]:
        (args.output / f"{name}.call").write_bytes(
            bytes.fromhex("e80d0b8c") + word(32) + blob(j)
        )


if __name__ == "__main__":
    main()
