// trace.start, trace.read, trace.write and trace.stop over --control-stdio: a
// trace logs calls to the watched entries, direct or through a function value,
// in the order they ran, marks where each request let the guest run and each
// frame the guest presented, and keeps the part of the screen it was asked to.
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const MOVI: u32 = 0x02 << 26;
const MOV: u32 = 0x01 << 26;
const CALL: u32 = 0x1B << 26;
const OUT: u32 = 0x17 << 26;
const HALT: u32 = 0x3F << 26;
const PC: u32 = 0x08;
const LR: u32 = 0x0C;

fn session(dir: &Path, profile: bool, requests: &[Value]) -> Vec<Value> {
    let program = [
        MOVI | (2 << 21) | 0x20,       // 0x00: a function value
        MOVI | (LR << 21) | 0x0C,      // 0x04: where it returns
        MOV | (PC << 21) | (2 << 16),  // 0x08: call it
        CALL | 0x1C,                   // 0x0C: call 0x28
        MOVI | 1,                      // 0x10
        OUT | 0x38,                    // 0x14: DISPLAY_SWAP ends the key press
        HALT,                          // 0x18
        0,                             // 0x1C
        MOVI | (1 << 21) | 7,          // 0x20
        MOV | (PC << 21) | (LR << 16), // 0x24: return
        MOV | (PC << 21) | (LR << 16), // 0x28: return
    ];
    run(dir, &program, profile, requests)
}

// Runs `program` under --control-stdio and serves `requests`, in order.
fn run(dir: &Path, program: &[u32], profile: bool, requests: &[Value]) -> Vec<Value> {
    let image = dir.join("trace.bin");
    let bytes: Vec<u8> = program.iter().flat_map(|word| word.to_be_bytes()).collect();
    std::fs::write(&image, bytes).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_myemu"));
    command.arg("-i").arg(&image).arg("--control-stdio");
    if profile {
        command.arg("--profile").arg(dir.join("profile.json"));
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (id, request) in requests.iter().enumerate() {
        let mut request = request.clone();
        request["id"] = json!(id);
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "myemu failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn temporary(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("myemu-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// (kind, pc or method, retired) for each event.
fn summary(events: &Value) -> Vec<(String, Value, u64)> {
    events
        .as_array()
        .unwrap()
        .iter()
        .map(|event| {
            let what = event
                .get("pc")
                .or_else(|| event.get("method"))
                .cloned()
                .unwrap_or(Value::Null);
            (
                event["kind"].as_str().unwrap().to_string(),
                what,
                event["retired"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn a_trace_logs_watched_calls_in_order() {
    let dir = temporary("trace");
    let path = dir.join("trace.json");
    let replies = session(
        &dir,
        true,
        &[
            json!({"method": "trace.read"}),
            json!({"method": "trace.start", "params": {
                "watch": [0x20, {"pc": 0x28, "space": 0}],
                "frames": {"x": 1, "y": 2, "width": 3, "height": 4},
            }}),
            json!({"method": "input.key.press", "params": {"key": "a"}}),
            json!({"method": "trace.read", "params": {"since": 1}}),
            json!({"method": "trace.write", "params": {
                "path": path.to_str().unwrap(),
                "frames": dir.join("frames").to_str().unwrap(),
            }}),
            json!({"method": "trace.stop"}),
        ],
    );
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let picture = std::fs::read(dir.join("frames").join("frame-0.png")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(replies.len(), 6);
    assert_eq!(replies[0]["error"]["code"], "trace_off", "{}", replies[0]);
    assert_eq!(replies[1]["result"]["watching"], 2, "{}", replies[1]);
    assert_eq!(replies[2]["ok"], true, "{}", replies[2]);

    let read = &replies[3]["result"];
    assert_eq!(read["next"], 6);
    let expected = vec![
        ("enter".to_string(), json!(0x20), 3),
        ("exit".to_string(), json!(0x20), 5),
        ("enter".to_string(), json!(0x28), 6),
        ("exit".to_string(), json!(0x28), 7),
        // The swap counts the instruction that made it, as a call does.
        ("swap".to_string(), Value::Null, 9),
    ];
    assert_eq!(summary(&read["events"]), expected);
    assert_eq!(read["events"][4]["frame"], 0);
    assert_eq!(
        read["options"]["frames"],
        json!({"x": 1, "y": 2, "width": 3, "height": 4})
    );

    assert_eq!(written["format"], 1);
    let all = summary(&written["events"]);
    assert_eq!(all[0], ("request".to_string(), json!("input.key.press"), 0));
    assert_eq!(all[1..], expected[..]);
    assert_eq!(replies[4]["result"]["events"], 6);
    assert_eq!(replies[4]["result"]["frames"], 1);
    // The PNG's IHDR: the rectangle asked for, 3 by 4.
    assert_eq!(&picture[1..4], b"PNG");
    assert_eq!(&picture[16..24], &[0, 0, 0, 3, 0, 0, 0, 4]);
    assert_eq!(
        replies[5]["result"],
        json!({"events": 6, "truncated": false})
    );
}

#[test]
fn a_trace_needs_the_profiler() {
    let dir = temporary("trace-off");
    let replies = session(
        &dir,
        false,
        &[json!({"method": "trace.start", "params": {"watch": [0x20]}})],
    );
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(replies[0]["error"]["code"], "profile_off", "{}", replies[0]);
}

#[test]
fn numbers_past_u32_are_rejected_not_truncated() {
    // 2^32 used to be cut to 0 in the object form and in "since", so a
    // client asking for an impossible PC silently watched PC 0 instead.
    let dir = temporary("trace-u32");
    let replies = session(
        &dir,
        true,
        &[
            json!({"method": "trace.start", "params": {"watch": [{"pc": 4294967296u64}]}}),
            json!({"method": "trace.start", "params": {"watch": [{"pc": 0x20, "space": 4294967296u64}]}}),
            json!({"method": "trace.start", "params": {"watch": [{"pc": 4294967295u64}]}}),
            json!({"method": "trace.read", "params": {"since": 4294967296u64}}),
            json!({"method": "trace.read", "params": {"since": 0}}),
        ],
    );
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(replies.len(), 5);
    assert_eq!(
        replies[0]["error"]["code"], "invalid_params",
        "{}",
        replies[0]
    );
    assert_eq!(
        replies[1]["error"]["code"], "invalid_params",
        "{}",
        replies[1]
    );
    assert_eq!(replies[2]["result"]["watching"], 1, "{}", replies[2]);
    assert_eq!(
        replies[3]["error"]["code"], "invalid_params",
        "{}",
        replies[3]
    );
    assert_eq!(replies[4]["ok"], true, "{}", replies[4]);
}

#[test]
fn next_frame_runs_the_guest_to_its_next_swap() {
    // Swaps, counts down for longer than input.key.press runs at a time, and
    // swaps again.
    const ADDIS: u32 = 0x19 << 26;
    const JNZ: u32 = 0x0F << 26;
    let program: [u32; 7] = [
        MOVI | 1,                      // 0x00: r0 = 1
        OUT | 0x38,                    // 0x04: DISPLAY_SWAP
        MOVI | (2 << 21) | 150_000,    // 0x08: r2 = 150000
        ADDIS | (2 << 21) | 0x1F_FFFF, // 0x0C: r2 -= 1
        JNZ | (0x3FF_FFFC),            // 0x10: back to 0x0C while r2 != 0
        OUT | 0x38,                    // 0x14: DISPLAY_SWAP
        HALT,                          // 0x18
    ];
    let dir = temporary("next-frame");
    let replies = run(
        &dir,
        &program,
        true,
        &[
            json!({"method": "trace.start", "params": {"watch": []}}),
            json!({"method": "input.key.press", "params": {"key": "a"}}),
            json!({"method": "screen.next_frame"}),
            json!({"method": "trace.read"}),
        ],
    );
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(replies[1]["result"]["frame"], 1, "{}", replies[1]);
    assert_eq!(replies[2]["result"]["frame"], 2, "{}", replies[2]);
    let kinds: Vec<String> = summary(&replies[3]["result"]["events"])
        .into_iter()
        .map(|(kind, what, _)| format!("{kind} {what}"))
        .collect();
    assert_eq!(
        kinds,
        [
            "request \"input.key.press\"",
            "swap null",
            "request \"screen.next_frame\"",
            "swap null",
        ]
    );
}
