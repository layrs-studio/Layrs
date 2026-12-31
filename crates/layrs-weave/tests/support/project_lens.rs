//! A Lens of a project for the tests of several crates: `acme.code`, for the
//! files of `layrs.code`, with a small WASM module.
use layrs_core::scm::canonical_json;
use layrs_lens_sdk::*;
use layrs_weave::{
    reconciliation::{FailureAction, FileMergeOutcome, FileMergePolicy},
    wasm_host::{SandboxLimits, WasmHost},
};
use serde_json::Value;

const PROTOCOL: &str = "layrs.native-lens-worker.v1";
/// Where the module gets its input.
const INPUT: i64 = 0x10000;

/// The policy under which `answering` answers.
pub fn policy() -> FileMergePolicy {
    FileMergePolicy {
        unsupported: FailureAction::StructuralFallback,
        quota: FailureAction::Reject,
        limits: Default::default(),
    }
}

pub fn manifest(module: &[u8]) -> LensManifest {
    let packets = include_str!("../../../../deploy/lenses/builtin-packets.json");
    let packets: Vec<Value> = serde_json::from_str(packets).unwrap();
    let mut packets = packets.into_iter();
    let code = packets.find(|packet| packet["manifest"]["id"] == "layrs.code");
    let mut manifest = code.unwrap()["manifest"].take();
    manifest["id"] = "acme.code".into();
    let mut manifest: LensManifest = serde_json::from_value(manifest).unwrap();
    let bundle = manifest.bundle.as_mut().unwrap();
    bundle.entrypoints.reconcile.as_mut().unwrap().digest = sha256_digest(module);
    bundle.entrypoints.viewer = None;
    bundle.signature = None;
    manifest.digest = None;
    manifest.digest = Some(sha256_digest(&canonical_json(&manifest).unwrap()));
    manifest
}

/// The host of a project that has this module as its Lens.
pub fn host(module: &[u8], limits: SandboxLimits) -> WasmHost {
    let mut executable = std::env::current_exe().unwrap();
    executable.pop();
    executable.pop();
    executable.push(format!("layrs-lens-worker{}", std::env::consts::EXE_SUFFIX));
    let digest = sha256_digest(&std::fs::read(&executable).expect("build the Lens worker first"));
    WasmHost::open(&executable, &digest, limits)
        .unwrap()
        .with_package(manifest(module), module.to_vec())
        .unwrap()
}

/// A conflict of these pieces: a text, or the base, existing and incoming texts
/// of a block.
pub fn conflict(pieces: &[&[&str]]) -> LensReconcileResult {
    let mut blocks = vec![];
    let segments = pieces.iter().map(|piece| {
        let id = format!("block-{}", blocks.len());
        let (kind, text, block_id) = match **piece {
            [text] => (LensConflictSegmentKind::Text, Some(text.into()), None),
            [base, existing, incoming] => {
                blocks.push(LensConflictBlock::new(
                    &id,
                    base,
                    existing,
                    incoming,
                    vec![],
                ));
                (LensConflictSegmentKind::Block, None, Some(id))
            }
            _ => panic!("neither a text nor a block"),
        };
        LensConflictSegment {
            kind,
            text,
            block_id,
        }
    });
    let segments = segments.collect();
    LensReconcileResult::conflicted("", LensReconcileContent::present(""), blocks, segments)
}

/// A module that gives this answer to any request.
pub fn answering(answer: LensReconcileResult) -> Vec<u8> {
    // The host expects its request in the reply, and both end with it.
    let text = |value: Value| String::from_utf8(canonical_json(&value).unwrap()).unwrap();
    let outcome = FileMergeOutcome::Semantic(answer);
    let plan = serde_json::json!({"outcome": outcome, "policy": policy(), "request": null});
    let reply = text(serde_json::json!({"protocol": PROTOCOL, "result": {"Ok": plan}}));
    let reply = reply.strip_suffix("null}}}").unwrap();
    let before =
        text(serde_json::json!({"policy": policy(), "protocol": PROTOCOL, "request": null}));
    let before = before.strip_suffix("null}").unwrap().len() as i64;
    let length = reply.len() as i64;
    let start = INPUT + before - length;

    let i32_const = |n: i64| [vec![0x41], signed(n)].concat();
    let copy = [&i32_const(start)[..], &i32_const(0), &i32_const(length)].concat();
    let reconcile = [
        // memory.copy of the reply, from address 0 to just before the request
        &[0][..],
        &copy,
        &[0xfc, 0x0a, 0, 0],
        // "}}" after the input
        &[0x20, 0, 0x20, 1, 0x6a],
        &i32_const(0x7d7d),
        &[0x3b, 0, 0],
        // start << 32 | (length of the input + what the reply has more)
        &[0x42],
        &signed((start << 32) + length - before + 2),
        &[0x20, 1, 0xad, 0x7c, 0x0b],
    ]
    .concat();
    let allocate = [&[0][..], &i32_const(INPUT), &[0x0b]].concat();
    module(&allocate, &reconcile, reply.as_bytes())
}

/// A module whose `layrs_reconcile` is `unreachable`.
pub fn trapping() -> Vec<u8> {
    module(&[0, 0x41, 0x10, 0x0b], &[0, 0, 0x0b], b"")
}

fn module(allocate: &[u8], reconcile: &[u8], data: &[u8]) -> Vec<u8> {
    let sized = |bytes: &[u8]| [size(bytes.len()), bytes.to_vec()].concat();
    let section = |id: u8, content: &[u8]| [vec![id], sized(content)].concat();
    let exports = [
        &b"\x03\x06memory\x02\x00"[..],
        b"\x0elayrs_allocate\x00\x00\x0flayrs_reconcile\x00\x01",
    ];
    [
        b"\0asm\x01\0\0\0".to_vec(),
        section(1, b"\x02\x60\x01\x7f\x01\x7f\x60\x02\x7f\x7f\x01\x7e"),
        section(3, b"\x02\x00\x01"),
        section(5, b"\x01\x00\x10"),
        section(7, &exports.concat()),
        section(
            10,
            &[&[2][..], &sized(allocate), &sized(reconcile)].concat(),
        ),
        section(11, &[&b"\x01\x00\x41\x00\x0b"[..], &sized(data)].concat()),
    ]
    .concat()
}

/// LEB128 of a length.
fn size(mut n: usize) -> Vec<u8> {
    let mut bytes = vec![];
    while n > 0x7f {
        bytes.push(n as u8 | 0x80);
        n >>= 7;
    }
    bytes.push(n as u8);
    bytes
}

/// LEB128 of a constant.
fn signed(mut n: i64) -> Vec<u8> {
    let mut bytes = vec![];
    while !(-0x40..0x40).contains(&n) {
        bytes.push(n as u8 | 0x80);
        n >>= 7;
    }
    bytes.push(n as u8 & 0x7f);
    bytes
}
