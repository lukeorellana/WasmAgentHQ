"""Generate genuinely distinct compiled wasm32-wasip2 components (wasm-i4c.8.2).

Unlike custom-section padding, each generated crate contains distinct Rust control-flow
and lookup tables compiled into genuinely different WebAssembly code sections, so Wasmtime
Cranelift compilation time and resident code-cache memory reflect real multi-component workloads.
"""
from __future__ import annotations

import hashlib
from pathlib import Path
import shutil
import subprocess
import tempfile


def generate_distinct_components(
    wit_dir: Path,
    out_dir: Path,
    count: int,
    wit_bindgen_version: str = "0.42.1",
) -> list[dict]:
    """Build `count` genuinely distinct wasm32-wasip2 components implementing `shared-agent`."""
    if count < 1:
        raise ValueError("count must be >= 1")
    out_dir.mkdir(parents=True, exist_ok=True)
    wit_dir = wit_dir.resolve()
    artifacts: list[dict] = []

    with tempfile.TemporaryDirectory(prefix="wasmhq-distinct-gen-") as tmp:
        root = Path(tmp)
        members = []
        for idx in range(count):
            name = f"distinct_agent_{idx:03d}"
            pkg_dir = root / name
            (pkg_dir / "src").mkdir(parents=True, exist_ok=True)
            members.append(f'"{name}"')
            (pkg_dir / "Cargo.toml").write_text(
                f'[package]\n'
                f'name = "{name}"\n'
                f'version = "0.1.0"\n'
                f'edition = "2024"\n'
                f'license = "Apache-2.0"\n\n'
                f'[lib]\n'
                f'crate-type = ["cdylib"]\n\n'
                f'[dependencies]\n'
                f'wit-bindgen = {{ version = "{wit_bindgen_version}", default-features = false, features = ["macros", "realloc"] }}\n',
                encoding="utf-8",
            )
            # Distinct non-trivial computation + unique static lookup table per component
            # so LLVM/Cranelift emit genuinely different code and data sections.
            table_vals = ", ".join(str(((idx + 1) * (j * 31 + 17)) & 0xFFFF) for j in range(64))
            (pkg_dir / "src" / "lib.rs").write_text(
                f'#![allow(clippy::too_many_arguments)]\n'
                f'wit_bindgen::generate!({{\n'
                f'    path: "{wit_dir.as_posix()}",\n'
                f'    world: "shared-agent",\n'
                f'}});\n\n'
                f'const TABLE: [u16; 64] = [{table_vals}];\n'
                f'const SEED: u64 = {((idx + 1) * 2654435761) & 0xFFFFFFFF};\n\n'
                f'struct DistinctAgent;\n\n'
                f'impl Guest for DistinctAgent {{\n'
                f'    fn invoke(request: CoreRequest) -> CoreResponse {{\n'
                f'        let mut acc = SEED;\n'
                f'        for (i, b) in request.body.iter().enumerate() {{\n'
                f'            let t = TABLE[(i + {idx}) % TABLE.len()] as u64;\n'
                f'            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(t ^ (*b as u64));\n'
                f'        }}\n'
                '        let resp = format!(\n'
                '            r#"{{"status":"complete","checkpoint":{{"revision":1,"schemaVersion":"v1","state":{{"variant":{variant}}}}},"result":{{"variant":{variant},"digest":{acc}}}}}"#,\n'
                f'            variant = {idx},\n'
                '            acc = acc,\n'
                '        );\n'
                f'        CoreResponse {{ status: 200, body: resp.into_bytes() }}\n'
                f'    }}\n'
                f'}}\n\n'
                f'export!(DistinctAgent);\n',
                encoding="utf-8",
            )

        (root / "Cargo.toml").write_text(
            f'[workspace]\nmembers = [{", ".join(members)}]\nresolver = "2"\n',
            encoding="utf-8",
        )
        res = subprocess.run(
            [
                "cargo", "build", "--release",
                "--manifest-path", str(root / "Cargo.toml"),
                "--workspace", "--target", "wasm32-wasip2",
            ],
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        if res.returncode != 0:
            raise RuntimeError(f"distinct component build failed:\n{res.stderr}\n{res.stdout}")
        release_dir = root / "target" / "wasm32-wasip2" / "release"
        for idx in range(count):
            name = f"distinct_agent_{idx:03d}"
            src = release_dir / f"{name}.wasm"
            dst = out_dir / f"{name}.wasm"
            shutil.copy2(src, dst)
            raw = dst.read_bytes()
            artifacts.append({
                "name": f"{name}.wasm",
                "bytes": len(raw),
                "sha256": hashlib.sha256(raw).hexdigest(),
            })
    return artifacts
