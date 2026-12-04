// memory.read over --control-stdio: physical RAM as the guest left it, read
// without running the guest, and refused past RAM or past its size limit.
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const MOVI: u32 = 0x02 << 26;
const ST: u32 = 0x04 << 26;
const OUT: u32 = 0x17 << 26;
const HALT: u32 = 0x3F << 26;

const PROGRAM: [u32; 6] = [
    MOVI | (1 << 21) | 0x100,     // 0x00: r1 = 0x100
    MOVI | (2 << 21) | 0x1234,    // 0x04: r2 = 0x1234
    ST | (1 << 21) | (2 << 16),   // 0x08: [r1] = r2
    MOVI | 1,                     // 0x0C
    OUT | 0x38,                   // 0x10: DISPLAY_SWAP ends screen.next_frame
    HALT,                         // 0x14
];

// The tests run at once: each has a directory of its own.
fn session(name: &str, requests: &[Value]) -> Vec<Value> {
    let dir = std::env::temp_dir().join(format!("myemu-memory-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let image = dir.join("memory.bin");
    let bytes: Vec<u8> = PROGRAM.iter().flat_map(|word| word.to_be_bytes()).collect();
    std::fs::write(&image, bytes).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_myemu"))
        .arg("-i")
        .arg(&image)
        .arg("--control-stdio")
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
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(output.status.success(), "myemu failed:\n{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn read(address: u64, length: u64) -> Value {
    json!({"method": "memory.read", "params": {"address": address, "length": length}})
}

#[test]
fn memory_read_shows_ram_as_the_guest_left_it() {
    let replies = session("left", &[
        json!({"method": "session.hello"}),
        read(0x100, 4),
        json!({"method": "screen.next_frame"}),
        read(0x100, 4),
        read(0, 8),
        read(0x1FFF_FFFC, 4),
    ]);
    assert_eq!(replies.len(), 6);
    let capabilities = replies[0]["result"]["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("memory.read")), "{}", replies[0]);
    // The guest runs only while a request is served: before it ran, the word is zero.
    assert_eq!(replies[1]["result"], json!({"address": 0x100, "length": 4, "hex": "00000000"}));
    // The store the program made, big-endian as the guest wrote it.
    assert_eq!(replies[3]["result"]["hex"], "00001234", "{}", replies[3]);
    // The program itself, loaded at 0.
    let words: String = PROGRAM[..2].iter().map(|word| format!("{word:08x}")).collect();
    assert_eq!(replies[4]["result"]["hex"], json!(words));
    // The last word of the 512 MB of RAM.
    assert_eq!(replies[5]["result"]["hex"], "00000000", "{}", replies[5]);
}

#[test]
fn memory_read_refuses_what_is_not_ram_or_too_long() {
    let replies = session("refuses", &[
        read(0x1FFF_FFFC, 8),
        read(0x2400_0000, 4),
        read(0, 0),
        read(0, 64 * 1024 + 1),
        read(0, 64 * 1024),
        json!({"method": "memory.read", "params": {"address": 0}}),
    ]);
    assert_eq!(replies.len(), 6);
    assert_eq!(replies[0]["error"]["code"], "out_of_range", "{}", replies[0]);
    // MMIO is no RAM: reading it here would be a device access.
    assert_eq!(replies[1]["error"]["code"], "out_of_range", "{}", replies[1]);
    assert_eq!(replies[2]["error"]["code"], "invalid_params", "{}", replies[2]);
    assert_eq!(replies[3]["error"]["code"], "invalid_params", "{}", replies[3]);
    assert_eq!(replies[4]["result"]["hex"].as_str().unwrap().len(), 128 * 1024);
    assert_eq!(replies[5]["error"]["code"], "invalid_params", "{}", replies[5]);
}
