// Two myemu processes wired together with --net-udp-bind/--net-udp-peer, each
// driven over --control-stdio. Each guest sends a frame, sleeps in WFI with
// no timer, and takes the other's frame from its interrupt handler. A guest
// runs only while a request is served, so machine.run keeps each going in
// turn: a frame sent to a machine between requests waits in its socket.
use std::io::{BufRead, BufReader, Write};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

const MOVI: u32 = 0x02 << 26;
const ST: u32 = 0x04 << 26;
const JMP: u32 = 0x0D << 26;
const IN: u32 = 0x16 << 26;
const OUT: u32 = 0x17 << 26;
const EI: u32 = 0x1E << 26;
const WFI: u32 = 0x21 << 26;
const HALT: u32 = 0x3F << 26;
const R1: u32 = 1 << 21;
const R2: u32 = 2 << 21;
const R3: u32 = 3 << 21;

const IRQ_VECTOR: u32 = 0x80;
const NET_CMD: u32 = 0x130;
const NET_STATUS: u32 = 0x134;
const NET_ADDR: u32 = 0x138;
const NET_LEN: u32 = 0x13C;
const FRAME: usize = 0x1000;
const FRAME_LEN: usize = 64;

// The program, with `frame` at 0x1000. The handler leaves the frame it took
// at 0x2000, its length at 0x3000, STATUS after the copy at 0x3004 and the
// NIC's MAC at 0x3008.
fn image(frame: &[u8]) -> Vec<u8> {
    let start = [
        MOVI | R1 | 0x100,
        OUT | R1 | IRQ_VECTOR,
        MOVI | R1 | FRAME as u32,
        OUT | R1 | NET_ADDR,
        MOVI | R1 | FRAME_LEN as u32,
        OUT | R1 | NET_LEN,
        MOVI | R1 | 1,
        OUT | R1 | NET_CMD, // TX
        EI,
        WFI,
        JMP | 0x3FF_FFFC, // back to the WFI
    ];
    let handler = [
        IN | R2 | NET_LEN, // the head frame's length
        MOVI | R1 | 0x2000,
        OUT | R1 | NET_ADDR,
        MOVI | R1 | 1518,
        OUT | R1 | NET_LEN,
        MOVI | R1 | 2,
        OUT | R1 | NET_CMD, // RX
        IN | R3 | NET_STATUS,
        MOVI | R1 | 0x3000,
        ST | R1 | (2 << 16),
        MOVI | R1 | 0x3004,
        ST | R1 | (3 << 16),
        MOVI | R1 | 0x3008,
        OUT | R1 | NET_ADDR,
        MOVI | R1 | 3,
        OUT | R1 | NET_CMD, // MAC
        HALT,
    ];
    let mut bytes = vec![0u8; FRAME + frame.len()];
    for (at, words) in [(0, &start[..]), (0x100, &handler[..])] {
        for (i, word) in words.iter().enumerate() {
            bytes[at + i * 4..at + i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
    }
    bytes[FRAME..].copy_from_slice(frame);
    bytes
}

struct Emulator {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Emulator {
    fn start(dir: &Path, name: &str, frame: &[u8], args: &[String]) -> Self {
        let program = dir.join(format!("{name}.bin"));
        std::fs::write(&program, image(frame)).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_myemu"))
            .arg("-i")
            .arg(&program)
            .args(["--control-stdio", "--timer-interval", "0"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout, next_id: 0 }
    }

    // One request and its reply.
    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let request = json!({"id": self.next_id, "method": method, "params": params});
        writeln!(self.stdin, "{request}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        assert!(!line.is_empty(), "myemu ended during {method}");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], json!(self.next_id), "{reply}");
        reply
    }

    fn result(&mut self, method: &str, params: Value) -> Value {
        let reply = self.call(method, params);
        assert_eq!(reply["ok"], json!(true), "{method}: {reply}");
        reply["result"].clone()
    }

    fn memory(&mut self, address: u32, length: usize) -> Vec<u8> {
        let result = self.result("memory.read", json!({"address": address, "length": length}));
        let hex = result["hex"].as_str().unwrap();
        (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }

    fn word(&mut self, address: u32) -> u32 {
        u32::from_be_bytes(self.memory(address, 4).try_into().unwrap())
    }

    // Ends the session; returns what the emulator wrote to stderr.
    fn finish(self) -> String {
        drop(self.stdin);
        let output = self.child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "myemu failed:\n{stderr}");
        stderr
    }
}

// A loopback port nothing is using now. The emulator binds it a moment later.
fn free_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn network(bind: u16, peer: u16, mac: &str, pcap: &Path) -> Vec<String> {
    [
        "--net-udp-bind",
        &format!("127.0.0.1:{bind}"),
        "--net-udp-peer",
        &format!("127.0.0.1:{peer}"),
        "--net-mac",
        mac,
        "--net-pcap",
        pcap.to_str().unwrap(),
    ]
    .map(String::from)
    .to_vec()
}

fn temporary(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("myemu-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn two_machines_trade_frames_over_udp() {
    let dir = temporary("net-two-machines");
    let (port_a, port_b) = (free_port(), free_port());
    let frame_a: Vec<u8> = (0..FRAME_LEN as u8).map(|i| i.wrapping_mul(3)).collect();
    let frame_b: Vec<u8> = (0..FRAME_LEN as u8).map(|i| 0xff - i).collect();
    let (pcap_a, pcap_b) = (dir.join("a.pcap"), dir.join("b.pcap"));
    let mut a = Emulator::start(&dir, "a", &frame_a, &network(port_a, port_b, "02:00:00:00:00:01", &pcap_a));
    let mut b = Emulator::start(&dir, "b", &frame_b, &network(port_b, port_a, "02:00:00:00:00:02", &pcap_b));

    let hello = a.result("session.hello", json!({}));
    assert!(hello["capabilities"].as_array().unwrap().contains(&json!("machine.run")), "{hello}");
    b.result("session.hello", json!({}));
    for params in [json!({}), json!({"ms": 0}), json!({"ms": 2001}), json!({"ms": -1})] {
        let reply = a.call("machine.run", params.clone());
        assert_eq!(reply["error"]["code"], "invalid_params", "{params}: {reply}");
    }

    // A sends, then sleeps: nothing has come from B yet.
    let ran = a.result("machine.run", json!({"ms": 100}));
    assert!(ran["instructions"].as_u64().unwrap() >= 10, "{ran}");
    assert_eq!(a.word(0x3000), 0, "A is still waiting");
    // B sends, and finds A's frame in its socket.
    b.result("machine.run", json!({"ms": 100}));
    // A wakes for B's frame.
    a.result("machine.run", json!({"ms": 100}));

    for (machine, received, mac) in [(&mut a, &frame_b, [2, 0, 0, 0, 0, 1]), (&mut b, &frame_a, [2, 0, 0, 0, 0, 2])] {
        assert_eq!(&machine.memory(0x2000, FRAME_LEN), received);
        assert_eq!(machine.word(0x3000), FRAME_LEN as u32, "NET_LEN read the head's length");
        assert_eq!(machine.word(0x3004), 1, "LINK_UP, nothing left, no error");
        assert_eq!(machine.memory(0x3008, 6), mac);
    }

    for (machine, pcap) in [(a, &pcap_a), (b, &pcap_b)] {
        let stderr = machine.finish();
        assert!(stderr.contains("tx 1 frames, 64 bytes; rx 1 frames, 64 bytes"), "{stderr}");
        let capture = std::fs::read(pcap).unwrap();
        assert_eq!(capture.len(), 24 + 2 * (16 + FRAME_LEN));
        assert_eq!(&capture[..4], &[0xd4, 0xc3, 0xb2, 0xa1]);
        // Both in the order they happened: A sent before B ran, and B took
        // A's frame at its first service point, before its own TX.
        assert_eq!(&capture[24 + 16..24 + 16 + FRAME_LEN], &frame_a[..]);
        assert_eq!(&capture[capture.len() - FRAME_LEN..], &frame_b[..]);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_bind_that_fails_is_a_startup_error() {
    let taken = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let dir = temporary("net-bind-taken");
    let program = dir.join("halt.bin");
    std::fs::write(&program, HALT.to_be_bytes()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_myemu"))
        .arg("-i")
        .arg(&program)
        .args(["--headless", "--net-udp-bind", &format!("127.0.0.1:{port}"), "--net-udp-peer", "127.0.0.1:9"])
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("Error: --net-udp-bind 127.0.0.1:{port}: ")), "{stderr}");
}
