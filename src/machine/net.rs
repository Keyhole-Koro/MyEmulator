//! MyNet: a point-to-point virtual Ethernet NIC. Each frame (destination MAC
//! to the end of the payload: no preamble, no FCS) travels as the payload of
//! one host UDP datagram to the one configured peer, so two emulators on a
//! host make a link without privileges or a bridge. The registers are the
//! NET_* constants; docs/design/mynet-virtual-nic.md is the design.
//!
//! Every command completes inside its CMD write, so there is no busy state.
//! ADDR is a physical RAM address, as for the SSD: never MMIO or VRAM, never
//! through the MMU. The socket is nonblocking and has no thread of its own:
//! the run loop polls it at its device service points, and an idle CPU
//! sleeps on it as well as on the timer (`idle_wait`).
use std::collections::VecDeque;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::constants::{
    IRQ_CAUSE_NET, NET_CMD_MAC, NET_CMD_RX, NET_CMD_TX, NET_MAX_FRAME, NET_MIN_FRAME,
    NET_RX_FIFO_DEPTH, NET_STATUS_ERROR, NET_STATUS_LINK_UP, NET_STATUS_RX_OVERRUN,
    NET_STATUS_RX_READY,
};

use super::Machine;
use super::ram::Ram;

// Datagrams taken at one service point, so a flooding peer costs the guest a
// bounded amount of host work between two runs of instructions.
const POLL_BUDGET: usize = 32;

/// The backend the command line asked for: --net-udp-bind, --net-udp-peer,
/// --net-mac and --net-pcap.
pub struct NetConfig {
    pub bind: SocketAddr,
    pub peer: SocketAddr,
    pub mac: Option<[u8; 6]>,
    pub pcap: Option<PathBuf>,
}

/// What the device did, for the exit report.
#[derive(Clone, Copy, Default)]
pub struct NetCounters {
    pub tx_frames: u64,
    pub tx_bytes: u64,
    pub rx_frames: u64,
    pub rx_bytes: u64,
    // Frames from the peer that found the FIFO full.
    pub rx_overrun_drops: u64,
    // Datagrams from anyone but the peer.
    pub foreign_peer_drops: u64,
    // Datagrams of 0 bytes or more than NET_MAX_FRAME.
    pub bad_length_drops: u64,
    // Commands refused for what the guest asked: an unknown command, a
    // length or range out of bounds, an RX buffer too small, an empty FIFO.
    pub dma_errors: u64,
    // Sends the host refused or cut short, and receives that failed.
    pub socket_errors: u64,
}

pub struct NetDevice {
    // None while no backend is configured: LINK_UP reads 0, a TX fails and
    // nothing ever arrives.
    link: Option<Link>,
    // All zeros while disabled.
    mac: [u8; 6],
    // The operands of the next command, as NET_ADDR and NET_LEN were written.
    addr: u32,
    len: u32,
    // RX_OVERRUN and ERROR, kept until the guest writes them back as 1s.
    sticky: u32,
    rx: VecDeque<Vec<u8>>,
    pcap: Option<Pcap>,
    counters: NetCounters,
}

struct Link {
    socket: UdpSocket,
    local: SocketAddr,
    peer: SocketAddr,
}

// Why a command failed: what the guest asked, or the host socket.
enum Refused {
    Command,
    Socket,
}

impl NetDevice {
    pub fn disabled() -> Self {
        Self {
            link: None,
            mac: [0; 6],
            addr: 0,
            len: 0,
            sticky: 0,
            rx: VecDeque::with_capacity(NET_RX_FIFO_DEPTH),
            pcap: None,
            counters: NetCounters::default(),
        }
    }

    /// Binds the host socket. A bind or a capture file that fails is a
    /// startup error, not a link that silently stays down.
    pub fn open(config: &NetConfig) -> Result<Self, String> {
        let socket = UdpSocket::bind(config.bind)
            .map_err(|e| format!("--net-udp-bind {}: {}", config.bind, e))?;
        Self::on_socket(socket, config)
    }

    // The device on a socket already bound: the rest of open, and how tests
    // get two machines on ephemeral ports that each know the other's.
    fn on_socket(socket: UdpSocket, config: &NetConfig) -> Result<Self, String> {
        let local = socket
            .set_nonblocking(true)
            .and_then(|()| socket.local_addr())
            .map_err(|e| format!("--net-udp-bind {}: {}", config.bind, e))?;
        // Locally administered and unicast, named after the port so two
        // machines on different ports differ: 02:00:00:00:HH:LL.
        let [high, low] = local.port().to_be_bytes();
        let mac = config.mac.unwrap_or([0x02, 0, 0, 0, high, low]);
        let pcap = match &config.pcap {
            Some(path) => Some(Pcap::create(path)?),
            None => None,
        };
        Ok(Self {
            link: Some(Link {
                socket,
                local,
                peer: config.peer,
            }),
            mac,
            pcap,
            ..Self::disabled()
        })
    }

    // NET_STATUS read: LINK_UP and RX_READY follow the device; the sticky
    // bits stay until acknowledged.
    pub fn status(&self) -> u32 {
        let mut status = self.sticky;
        if self.link.is_some() {
            status |= NET_STATUS_LINK_UP;
        }
        if !self.rx.is_empty() {
            status |= NET_STATUS_RX_READY;
        }
        status
    }

    // NET_STATUS write: 1s clear the sticky bits they cover. LINK_UP and
    // RX_READY are the device's to say, so writes to them do nothing.
    pub fn acknowledge(&mut self, value: u32) {
        self.sticky &= !value;
    }

    pub fn addr(&self) -> u32 {
        self.addr
    }

    pub fn set_addr(&mut self, value: u32) {
        self.addr = value;
    }

    pub fn set_len(&mut self, value: u32) {
        self.len = value;
    }

    // NET_LEN read: the length of the frame at the head of the FIFO, 0 when
    // it is empty. What the guest wrote there is the next command's operand,
    // as a UART's data register reads and writes different things.
    pub fn head_len(&self) -> u32 {
        self.rx.front().map_or(0, |frame| frame.len() as u32)
    }

    // A NET_CMD write. A command that fails sets ERROR and changes nothing
    // else: no frame sent, none popped, no RAM written.
    fn command(&mut self, cmd: u32, ram: &mut Ram) {
        let done = match cmd {
            NET_CMD_TX => self.transmit(ram),
            NET_CMD_RX => self.receive(ram),
            NET_CMD_MAC => ram
                .write(self.addr, &self.mac)
                .then_some(())
                .ok_or(Refused::Command),
            _ => Err(Refused::Command),
        };
        if let Err(refused) = done {
            match refused {
                Refused::Command => self.counters.dma_errors += 1,
                Refused::Socket => self.counters.socket_errors += 1,
            }
            self.sticky |= NET_STATUS_ERROR;
        }
    }

    // TX: LEN bytes at ADDR, one datagram to the peer. Short frames are the
    // guest's to pad; one under an Ethernet header is no frame at all.
    fn transmit(&mut self, ram: &Ram) -> Result<(), Refused> {
        let link = self.link.as_ref().ok_or(Refused::Command)?;
        let len = self.len as usize;
        if !(NET_MIN_FRAME..=NET_MAX_FRAME).contains(&len) {
            return Err(Refused::Command);
        }
        let frame = ram.read(self.addr, len).ok_or(Refused::Command)?;
        match link.socket.send_to(frame, link.peer) {
            Ok(sent) if sent == len => {}
            _ => return Err(Refused::Socket),
        }
        self.counters.tx_frames += 1;
        self.counters.tx_bytes += len as u64;
        capture(&mut self.pcap, frame);
        Ok(())
    }

    // RX: the head frame into the LEN bytes at ADDR, then pop it. The whole
    // buffer must be RAM, not only the part this frame fills, so a bad buffer
    // fails whatever arrives. On failure the frame stays at the head: to drop
    // one, the guest copies it somewhere it does not care about.
    fn receive(&mut self, ram: &mut Ram) -> Result<(), Refused> {
        let frame = self.rx.front().ok_or(Refused::Command)?;
        let capacity = self.len as usize;
        if frame.len() > capacity || ram.range(self.addr, capacity).is_none() {
            return Err(Refused::Command);
        }
        assert!(ram.write(self.addr, frame), "prevalidated DMA range");
        self.rx.pop_front();
        Ok(())
    }

    // A service point: take the datagrams waiting on the socket, at most
    // POLL_BUDGET. Returns whether a frame entered the FIFO.
    fn poll(&mut self) -> bool {
        let Some(link) = self.link.as_ref() else {
            return false;
        };
        // One byte over the limit, so an oversized datagram shows as one
        // rather than arriving cut to size.
        let mut buffer = [0u8; NET_MAX_FRAME + 1];
        let mut arrived = false;
        for _ in 0..POLL_BUDGET {
            let (len, from) = match link.socket.recv_from(&mut buffer) {
                Ok(received) => received,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    break;
                }
                // Counted, not ERROR: the guest's next command would take
                // the blame for something it did not ask for.
                Err(_) => {
                    self.counters.socket_errors += 1;
                    break;
                }
            };
            if from != link.peer {
                self.counters.foreign_peer_drops += 1;
            } else if len == 0 || len > NET_MAX_FRAME {
                self.counters.bad_length_drops += 1;
            } else if self.rx.len() == NET_RX_FIFO_DEPTH {
                self.counters.rx_overrun_drops += 1;
                self.sticky |= NET_STATUS_RX_OVERRUN;
            } else {
                let frame = buffer[..len].to_vec();
                self.counters.rx_frames += 1;
                self.counters.rx_bytes += len as u64;
                capture(&mut self.pcap, &frame);
                self.rx.push_back(frame);
                arrived = true;
            }
        }
        arrived
    }

    // The run loop's sleep while the CPU waits for an interrupt: `wait`, cut
    // short when a datagram arrives, so a sleeping guest hears a frame at
    // once, not at a timer tick a tickless guest may hold back for long.
    // poll(2) counts whole milliseconds, so the part of `wait` under one is
    // slept plainly: a frame then waits less than a millisecond, and a timer
    // tick is never late. Without a network this is just the sleep. Returns
    // whether a datagram ended the sleep.
    pub fn idle_wait(&self, wait: Duration) -> bool {
        let millis = wait.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
        let Some(link) = self.link.as_ref().filter(|_| millis > 0) else {
            std::thread::sleep(wait);
            return false;
        };
        let mut socket = libc::pollfd {
            fd: link.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd on the stack, for a socket that outlives the
        // call. An interrupted or failed poll just ends the sleep early.
        let ready = unsafe { libc::poll(&mut socket, 1, millis) };
        ready > 0 && socket.revents & libc::POLLIN != 0
    }

    // "mac 02:00:00:00:00:01, udp 127.0.0.1:9001 -> 127.0.0.1:9002"; None
    // while disabled.
    pub fn describe(&self) -> Option<String> {
        let link = self.link.as_ref()?;
        Some(format!(
            "mac {}, udp {} -> {}",
            format_mac(&self.mac),
            link.local,
            link.peer
        ))
    }

    // The exit report's lines, on stderr beside --io-stats. Nothing while
    // the network is disabled.
    pub fn report(&self) {
        let Some(description) = self.describe() else {
            return;
        };
        let c = &self.counters;
        eprintln!("\n=== MyNet ({description}) ===");
        eprintln!(
            "  tx {} frames, {} bytes; rx {} frames, {} bytes",
            c.tx_frames, c.tx_bytes, c.rx_frames, c.rx_bytes
        );
        eprintln!(
            "  dropped: {} rx overrun, {} foreign peer, {} bad length",
            c.rx_overrun_drops, c.foreign_peer_drops, c.bad_length_drops
        );
        eprintln!(
            "  errors: {} dma (refused commands), {} socket",
            c.dma_errors, c.socket_errors
        );
    }
}

fn format_mac(mac: &[u8; 6]) -> String {
    let bytes: Vec<String> = mac.iter().map(|byte| format!("{byte:02x}")).collect();
    bytes.join(":")
}

// A classic pcap capture that `tcpdump -r` reads: every frame sent, and every
// frame taken into the FIFO, stamped with the host's wall clock. Each record
// goes to the file whole as its frame passes, so a reader sees frames while
// the machine runs.
struct Pcap {
    file: File,
}

impl Pcap {
    fn create(path: &Path) -> Result<Self, String> {
        let fail = |e: std::io::Error| format!("--net-pcap {}: {}", path.display(), e);
        let mut file = File::create(path).map_err(fail)?;
        file.write_all(&pcap_header()).map_err(fail)?;
        Ok(Self { file })
    }
}

// Records one frame. A capture that cannot be written stops, said once; the
// machine runs on.
fn capture(pcap: &mut Option<Pcap>, frame: &[u8]) {
    let Some(capture) = pcap.as_mut() else {
        return;
    };
    if let Err(error) = capture.file.write_all(&pcap_record(frame, SystemTime::now())) {
        eprintln!("[myemu] warning: --net-pcap stopped: {error}");
        *pcap = None;
    }
}

// The file header: the magic, version 2.4, no time zone offset or accuracy,
// snaplen 65535 and LINKTYPE_ETHERNET (1). Little-endian: a reader tells the
// byte order by the magic.
fn pcap_header() -> [u8; 24] {
    let mut header = [0u8; 24];
    header[0..4].copy_from_slice(&0xa1b2_c3d4u32.to_le_bytes());
    header[4..6].copy_from_slice(&2u16.to_le_bytes());
    header[6..8].copy_from_slice(&4u16.to_le_bytes());
    header[16..20].copy_from_slice(&65535u32.to_le_bytes());
    header[20..24].copy_from_slice(&1u32.to_le_bytes());
    header
}

// One record: seconds and microseconds since the epoch, the bytes kept and
// the bytes on the wire (the same: no frame reaches the snaplen), the frame.
fn pcap_record(frame: &[u8], at: SystemTime) -> Vec<u8> {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let len = (frame.len() as u32).to_le_bytes();
    let mut record = Vec::with_capacity(16 + frame.len());
    record.extend_from_slice(&(since.as_secs() as u32).to_le_bytes());
    record.extend_from_slice(&since.subsec_micros().to_le_bytes());
    record.extend_from_slice(&len);
    record.extend_from_slice(&len);
    record.extend_from_slice(frame);
    record
}

impl Machine {
    /// Connects the NIC to its UDP backend. Without this the device stays
    /// disabled: its registers read as a card whose link is down, and
    /// nothing else about the machine changes.
    pub fn enable_net(&mut self, config: &NetConfig) -> Result<(), String> {
        self.devices.net = NetDevice::open(config)?;
        Ok(())
    }

    /// The backend in one line for the startup message; None while disabled.
    pub fn net_description(&self) -> Option<String> {
        self.devices.net.describe()
    }

    /// Prints the device's counters at exit when the network is enabled.
    pub fn report_net(&self) {
        self.devices.net.report();
    }

    pub(super) fn service_net_command(&mut self, cmd: u32) {
        self.devices.net.command(cmd, &mut self.memory.ram);
    }

    // At a device service point: take what the socket holds, and raise the
    // interrupt if a frame entered the FIFO. Each poll that queues a frame
    // raises it, so a frame that arrives after the guest acknowledged the
    // cause raises it again, and a handler that acknowledges, then drains
    // until RX_READY clears, loses nothing.
    pub(super) fn service_net(&mut self) {
        if self.devices.net.poll() {
            self.interrupts.raise_irq(IRQ_CAUSE_NET);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NetConfig, NetDevice, pcap_header, pcap_record};
    use crate::constants::{
        IRQ_CAUSE_NET, IRQ_VECTOR_ADDR, NET_ADDR_ADDR, NET_CMD_ADDR, NET_CMD_MAC, NET_CMD_RX,
        NET_CMD_TX, NET_LEN_ADDR, NET_MAX_FRAME, NET_STATUS_ADDR, NET_STATUS_ERROR,
        NET_STATUS_LINK_UP, NET_STATUS_RX_OVERRUN, NET_STATUS_RX_READY, RAM_END_EXCLUSIVE,
        VRAM_BASE,
    };
    use crate::machine::Machine;
    use std::io::ErrorKind;
    use std::net::{SocketAddr, UdpSocket};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const BUFFER: u32 = 0x1000;

    // A socket on an ephemeral loopback port that waits at most 5 s.
    fn socket() -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        socket
    }

    fn config(bind: SocketAddr, peer: SocketAddr) -> NetConfig {
        NetConfig {
            bind,
            peer,
            mac: None,
            pcap: None,
        }
    }

    // A machine whose network talks to `peer`, from an ephemeral port.
    fn machine_talking_to(peer: &UdpSocket) -> Machine {
        let mut m = Machine::new(false, true);
        let any = "127.0.0.1:0".parse().unwrap();
        m.enable_net(&config(any, peer.local_addr().unwrap())).unwrap();
        m
    }

    fn address(m: &Machine) -> SocketAddr {
        m.devices.net.link.as_ref().unwrap().local
    }

    // Services the device until `done`: loopback delivery is quick, but not
    // guaranteed to have happened when send_to returns.
    fn service_until(m: &mut Machine, done: impl Fn(&NetDevice) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(&m.devices.net) {
            assert!(Instant::now() < deadline, "the datagrams never arrived");
            m.service_net();
            m.devices.net.idle_wait(Duration::from_millis(1));
        }
    }

    fn service_until_queued(m: &mut Machine, frames: usize) {
        service_until(m, |net| net.rx.len() >= frames);
    }

    // ADDR, LEN, then CMD, as a driver does; returns STATUS after.
    fn command(m: &mut Machine, cmd: u32, addr: u32, len: u32) -> u32 {
        m.bus_write_physical(NET_ADDR_ADDR, addr);
        m.bus_write_physical(NET_LEN_ADDR, len);
        m.bus_write_physical(NET_CMD_ADDR, cmd);
        m.bus_read_physical(NET_STATUS_ADDR)
    }

    fn write_ram(m: &mut Machine, addr: u32, bytes: &[u8]) {
        assert!(m.memory.ram.write(addr, bytes));
    }

    fn ram(m: &Machine, addr: u32, len: usize) -> Vec<u8> {
        m.memory.ram.read(addr, len).unwrap().to_vec()
    }

    // A frame of `len` bytes no other frame of the test shares.
    fn frame(seed: u32, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (seed.wrapping_mul(31).wrapping_add(i as u32 * 7)) as u8)
            .collect()
    }

    // Nothing more arrives at `socket` within a moment.
    fn assert_nothing_sent(socket: &UdpSocket) {
        socket.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut buffer = [0u8; 2048];
        let error = socket.recv_from(&mut buffer).unwrap_err();
        assert!(
            matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "{error}"
        );
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    }

    #[test]
    fn a_machine_without_a_network_reads_link_down_and_refuses_tx() {
        let mut m = Machine::new(false, true);
        assert_eq!(m.bus_read_physical(NET_STATUS_ADDR), 0, "reset: nothing set");
        assert_eq!(m.bus_read_physical(NET_LEN_ADDR), 0);
        assert_eq!(m.bus_read_physical(NET_ADDR_ADDR), 0);
        assert_eq!(m.bus_read_physical(NET_CMD_ADDR), 0);
        write_ram(&mut m, BUFFER, &frame(1, 60));
        assert_eq!(command(&mut m, NET_CMD_TX, BUFFER, 60), NET_STATUS_ERROR);
        m.bus_write_physical(NET_STATUS_ADDR, NET_STATUS_ERROR);
        assert_eq!(command(&mut m, NET_CMD_RX, BUFFER, 1518), NET_STATUS_ERROR);
        m.bus_write_physical(NET_STATUS_ADDR, NET_STATUS_ERROR);
        // The MAC of a machine without a network is all zeros.
        write_ram(&mut m, 0x2000, &[0xff; 6]);
        assert_eq!(command(&mut m, NET_CMD_MAC, 0x2000, 0), 0);
        assert_eq!(ram(&m, 0x2000, 6), [0; 6]);
        // Its service points raise nothing and its idle sleep is a sleep.
        m.poll_devices();
        assert_eq!(m.interrupts.cause & IRQ_CAUSE_NET, 0);
        let start = Instant::now();
        assert!(!m.devices.net.idle_wait(Duration::from_millis(5)));
        assert!(start.elapsed() >= Duration::from_millis(5));
    }

    #[test]
    fn tx_sends_one_datagram_holding_the_frame_in_ram() {
        let peer = socket();
        let mut m = machine_talking_to(&peer);
        let sent = frame(2, 60);
        write_ram(&mut m, BUFFER, &sent);
        assert_eq!(command(&mut m, NET_CMD_TX, BUFFER, 60), NET_STATUS_LINK_UP);
        let mut buffer = [0u8; 2048];
        let (len, from) = peer.recv_from(&mut buffer).unwrap();
        assert_eq!(&buffer[..len], &sent[..]);
        assert_eq!(from, address(&m), "from the bound address");
        assert_nothing_sent(&peer);
        assert_eq!(m.devices.net.counters.tx_frames, 1);
        assert_eq!(m.devices.net.counters.tx_bytes, 60);
        assert_eq!(m.interrupts.cause, 0, "a sent frame raises nothing");
        // The smallest and largest frames go too.
        for len in [14, NET_MAX_FRAME] {
            let sent = frame(len as u32, len);
            write_ram(&mut m, BUFFER, &sent);
            assert_eq!(command(&mut m, NET_CMD_TX, BUFFER, len as u32), NET_STATUS_LINK_UP);
            let (got, _) = peer.recv_from(&mut buffer).unwrap();
            assert_eq!(&buffer[..got], &sent[..]);
        }
    }

    #[test]
    fn a_received_frame_raises_cause_bit_10_and_rx_ready() {
        let peer = socket();
        let mut m = machine_talking_to(&peer);
        peer.send_to(&frame(3, 20), address(&m)).unwrap();
        service_until_queued(&mut m, 1);
        assert_eq!(IRQ_CAUSE_NET, 1 << 10);
        assert_eq!(m.interrupts.cause, IRQ_CAUSE_NET);
        assert!(m.interrupts.pending_irq);
        assert_eq!(
            m.bus_read_physical(NET_STATUS_ADDR),
            NET_STATUS_LINK_UP | NET_STATUS_RX_READY
        );
        assert_eq!(m.bus_read_physical(NET_LEN_ADDR), 20, "NET_LEN reads the head's length");
        // Writing LEN sets the next command's operand; reading still says
        // what is at the head.
        m.bus_write_physical(NET_LEN_ADDR, 1518);
        assert_eq!(m.bus_read_physical(NET_LEN_ADDR), 20);
        // Acknowledged, the cause stays clear until the next frame, which
        // raises it again though the FIFO was not empty.
        m.bus_write_physical(crate::constants::IRQ_CAUSE_ADDR, IRQ_CAUSE_NET);
        m.service_net();
        assert_eq!(m.interrupts.cause, 0, "no frame, no cause");
        peer.send_to(&frame(4, 30), address(&m)).unwrap();
        service_until_queued(&mut m, 2);
        assert_eq!(m.interrupts.cause, IRQ_CAUSE_NET);
        assert_eq!(m.bus_read_physical(NET_LEN_ADDR), 20, "still the first frame");
    }

    #[test]
    fn rx_copies_and_pops_only_on_success() {
        let peer = socket();
        let mut m = machine_talking_to(&peer);
        let sent = frame(5, 100);
        peer.send_to(&sent, address(&m)).unwrap();
        service_until_queued(&mut m, 1);
        write_ram(&mut m, BUFFER, &[0xee; 100]);
        // A buffer one byte short: ERROR, nothing written, the frame kept.
        let status = command(&mut m, NET_CMD_RX, BUFFER, 99);
        assert_eq!(status, NET_STATUS_LINK_UP | NET_STATUS_RX_READY | NET_STATUS_ERROR);
        assert_eq!(ram(&m, BUFFER, 100), [0xee; 100]);
        assert_eq!(m.bus_read_physical(NET_LEN_ADDR), 100);
        // A buffer that runs past RAM, though the frame would fit in RAM.
        m.bus_write_physical(NET_STATUS_ADDR, NET_STATUS_ERROR);
        let status = command(&mut m, NET_CMD_RX, RAM_END_EXCLUSIVE - 200, 1518);
        assert_ne!(status & NET_STATUS_ERROR, 0);
        assert_eq!(m.bus_read_physical(NET_LEN_ADDR), 100);
        // Enough room: copied and popped.
        m.bus_write_physical(NET_STATUS_ADDR, NET_STATUS_ERROR);
        assert_eq!(command(&mut m, NET_CMD_RX, BUFFER, 100), NET_STATUS_LINK_UP);
        assert_eq!(ram(&m, BUFFER, 100), sent);
        assert_eq!(m.bus_read_physical(NET_LEN_ADDR), 0);
        // Nothing left: RX is refused.
        let status = command(&mut m, NET_CMD_RX, BUFFER, 1518);
        assert_eq!(status, NET_STATUS_LINK_UP | NET_STATUS_ERROR);
        assert_eq!(ram(&m, BUFFER, 100), sent);
        assert_eq!(m.devices.net.counters.dma_errors, 3);
    }

    #[test]
    fn frames_come_out_in_the_order_they_arrived() {
        let peer = socket();
        let mut m = machine_talking_to(&peer);
        let frames: Vec<Vec<u8>> = (0..5).map(|i| frame(10 + i, 14 + i as usize * 50)).collect();
        for sent in &frames {
            peer.send_to(sent, address(&m)).unwrap();
        }
        service_until_queued(&mut m, frames.len());
        for sent in &frames {
            assert_eq!(m.bus_read_physical(NET_LEN_ADDR), sent.len() as u32);
            assert_eq!(command(&mut m, NET_CMD_RX, BUFFER, 1518) & NET_STATUS_ERROR, 0);
            assert_eq!(&ram(&m, BUFFER, sent.len()), sent);
        }
        assert_eq!(m.bus_read_physical(NET_STATUS_ADDR), NET_STATUS_LINK_UP);
        let counters = m.devices.net.counters;
        assert_eq!(counters.rx_frames, 5);
        assert_eq!(counters.rx_bytes, frames.iter().map(|f| f.len() as u64).sum::<u64>());
    }

    #[test]
    fn a_full_fifo_drops_new_frames_and_sets_rx_overrun() {
        let peer = socket();
        let mut m = machine_talking_to(&peer);
        for i in 0..33 {
            peer.send_to(&frame(i, 64), address(&m)).unwrap();
        }
        service_until(&mut m, |net| {
            net.counters.rx_frames + net.counters.rx_overrun_drops == 33
        });
        assert_eq!(m.devices.net.rx.len(), 32);
        assert_eq!(m.devices.net.counters.rx_overrun_drops, 1);
        let status = m.bus_read_physical(NET_STATUS_ADDR);
        assert_eq!(status, NET_STATUS_LINK_UP | NET_STATUS_RX_READY | NET_STATUS_RX_OVERRUN);
        // The newest was the one dropped.
        assert_eq!(m.devices.net.rx.front().unwrap(), &frame(0, 64));
        assert_eq!(m.devices.net.rx.back().unwrap(), &frame(31, 64));
        // Draining the FIFO does not clear the sticky bit; writing it does.
        while m.bus_read_physical(NET_STATUS_ADDR) & NET_STATUS_RX_READY != 0 {
            command(&mut m, NET_CMD_RX, BUFFER, 1518);
        }
        assert_eq!(m.bus_read_physical(NET_STATUS_ADDR), NET_STATUS_LINK_UP | NET_STATUS_RX_OVERRUN);
        m.bus_write_physical(NET_STATUS_ADDR, NET_STATUS_RX_OVERRUN);
        assert_eq!(m.bus_read_physical(NET_STATUS_ADDR), NET_STATUS_LINK_UP);
    }

    #[test]
    fn bad_commands_lengths_and_ranges_set_error_and_send_nothing() {
        let peer = socket();
        let mut m = machine_talking_to(&peer);
        write_ram(&mut m, BUFFER, &frame(6, 1600));
        write_ram(&mut m, RAM_END_EXCLUSIVE - 20, &[1; 20]);
        let cases: [(u32, u32, u32); 11] = [
            (0, BUFFER, 60),          // no such command
            (4, BUFFER, 60),          // nor this
            (u32::MAX, BUFFER, 60),   // nor this
            (NET_CMD_TX, BUFFER, 0),  // zero length
            (NET_CMD_TX, BUFFER, 13), // shorter than a header
            (NET_CMD_TX, BUFFER, 1519),
            (NET_CMD_TX, RAM_END_EXCLUSIVE - 20, 21), // runs off the end of RAM
            (NET_CMD_TX, u32::MAX - 4, 60),           // wraps around
            (NET_CMD_TX, VRAM_BASE, 60),              // DMA is RAM only
            (NET_CMD_TX, NET_CMD_ADDR, 60),
            (NET_CMD_MAC, RAM_END_EXCLUSIVE - 5, 0), // six bytes do not fit
        ];
        for (cmd, addr, len) in cases {
            let status = command(&mut m, cmd, addr, len);
            assert_eq!(status, NET_STATUS_LINK_UP | NET_STATUS_ERROR, "cmd {cmd} at {addr:#x} len {len}");
            m.bus_write_physical(NET_STATUS_ADDR, NET_STATUS_ERROR);
        }
        assert_eq!(ram(&m, RAM_END_EXCLUSIVE - 20, 20), [1; 20]);
        assert_nothing_sent(&peer);
        let counters = m.devices.net.counters;
        assert_eq!(counters.dma_errors, cases.len() as u64);
        assert_eq!(counters.tx_frames, 0);
        // The last 20 bytes of RAM are a frame like any other.
        assert_eq!(command(&mut m, NET_CMD_TX, RAM_END_EXCLUSIVE - 20, 20), NET_STATUS_LINK_UP);
        let mut buffer = [0u8; 64];
        assert_eq!(peer.recv_from(&mut buffer).unwrap().0, 20);
    }

    #[test]
    fn datagrams_from_strangers_and_of_bad_length_are_dropped() {
        let peer = socket();
        let stranger = socket();
        let mut m = machine_talking_to(&peer);
        let to = address(&m);
        stranger.send_to(&frame(7, 60), to).unwrap();
        peer.send_to(&[], to).unwrap();
        peer.send_to(&frame(8, NET_MAX_FRAME + 1), to).unwrap();
        peer.send_to(&frame(9, 4000), to).unwrap();
        // Frames shorter than a header reach the guest, to judge for itself.
        peer.send_to(&frame(10, 1), to).unwrap();
        peer.send_to(&frame(11, NET_MAX_FRAME), to).unwrap();
        service_until(&mut m, |net| {
            let c = net.counters;
            c.foreign_peer_drops + c.bad_length_drops + c.rx_frames == 6
        });
        let counters = m.devices.net.counters;
        assert_eq!(counters.foreign_peer_drops, 1);
        assert_eq!(counters.bad_length_drops, 3);
        assert_eq!(counters.rx_frames, 2);
        assert_eq!(m.devices.net.rx[0], frame(10, 1));
        assert_eq!(m.devices.net.rx[1], frame(11, NET_MAX_FRAME));
        assert_eq!(m.bus_read_physical(NET_STATUS_ADDR) & NET_STATUS_RX_OVERRUN, 0);
    }

    #[test]
    fn status_writes_clear_only_the_sticky_bits_written() {
        let peer = socket();
        let mut m = machine_talking_to(&peer);
        for i in 0..33 {
            peer.send_to(&frame(i, 20), address(&m)).unwrap();
        }
        service_until(&mut m, |net| net.counters.rx_overrun_drops > 0);
        command(&mut m, 9, BUFFER, 0);
        let all = NET_STATUS_LINK_UP | NET_STATUS_RX_READY | NET_STATUS_RX_OVERRUN | NET_STATUS_ERROR;
        assert_eq!(m.bus_read_physical(NET_STATUS_ADDR), all);
        m.bus_write_physical(NET_STATUS_ADDR, NET_STATUS_LINK_UP | NET_STATUS_RX_READY);
        assert_eq!(m.bus_read_physical(NET_STATUS_ADDR), all, "the device's own bits ignore writes");
        m.bus_write_physical(NET_STATUS_ADDR, NET_STATUS_ERROR);
        assert_eq!(m.bus_read_physical(NET_STATUS_ADDR), all & !NET_STATUS_ERROR);
        m.bus_write_physical(NET_STATUS_ADDR, u32::MAX);
        assert_eq!(m.bus_read_physical(NET_STATUS_ADDR), NET_STATUS_LINK_UP | NET_STATUS_RX_READY);
    }

    #[test]
    fn the_mac_command_writes_the_configured_or_derived_address() {
        let peer = socket();
        let mut m = Machine::new(false, true);
        m.enable_net(&NetConfig {
            mac: Some([0x02, 0, 0, 0, 0, 0x01]),
            ..config("127.0.0.1:0".parse().unwrap(), peer.local_addr().unwrap())
        })
        .unwrap();
        assert_eq!(command(&mut m, NET_CMD_MAC, BUFFER + 1, 0), NET_STATUS_LINK_UP);
        assert_eq!(ram(&m, BUFFER + 1, 6), [0x02, 0, 0, 0, 0, 0x01]);
        assert_eq!(m.net_description().unwrap().split(',').next(), Some("mac 02:00:00:00:00:01"));
        // Without --net-mac: 02:00:00:00 and the bind port.
        let mut m = machine_talking_to(&peer);
        let [high, low] = address(&m).port().to_be_bytes();
        assert_eq!(command(&mut m, NET_CMD_MAC, BUFFER, 0), NET_STATUS_LINK_UP);
        assert_eq!(ram(&m, BUFFER, 6), [0x02, 0, 0, 0, high, low]);
    }

    #[test]
    fn pcap_files_hold_a_header_and_one_record_per_frame() {
        assert_eq!(
            pcap_header(),
            [
                0xd4, 0xc3, 0xb2, 0xa1, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 1,
                0, 0, 0
            ]
        );
        let at = UNIX_EPOCH + Duration::from_micros(1_700_000_000_123_456);
        assert_eq!(
            pcap_record(&[0xaa, 0xbb], at),
            [
                0x00, 0xf1, 0x53, 0x65, // 1700000000 s
                0x40, 0xe2, 0x01, 0x00, // 123456 us
                2, 0, 0, 0, 2, 0, 0, 0, 0xaa, 0xbb
            ]
        );

        let path = std::env::temp_dir().join(format!("myemu-net-{}.pcap", std::process::id()));
        let peer = socket();
        let mut m = Machine::new(false, true);
        m.enable_net(&NetConfig {
            pcap: Some(path.clone()),
            ..config("127.0.0.1:0".parse().unwrap(), peer.local_addr().unwrap())
        })
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), pcap_header(), "a header before any frame");
        let sent = frame(12, 42);
        write_ram(&mut m, BUFFER, &sent);
        let before = SystemTime::now();
        command(&mut m, NET_CMD_TX, BUFFER, 42);
        let received = frame(13, 70);
        peer.send_to(&received, address(&m)).unwrap();
        service_until_queued(&mut m, 1);
        // Refused frames are not captured.
        command(&mut m, NET_CMD_TX, BUFFER, 13);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(bytes.len(), 24 + 16 + 42 + 16 + 70);
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let stamp = UNIX_EPOCH + Duration::new(u64::from(word(24)), word(28) * 1000);
        assert!(stamp + Duration::from_micros(1) >= before && stamp <= SystemTime::now());
        assert_eq!((word(32), word(36)), (42, 42));
        assert_eq!(&bytes[40..82], &sent[..]);
        assert_eq!((word(90), word(94)), (70, 70));
        assert_eq!(&bytes[98..], &received[..]);
    }

    #[test]
    fn an_idle_wait_ends_when_a_datagram_arrives() {
        let peer = socket();
        let m = machine_talking_to(&peer);
        let to = address(&m);
        let start = Instant::now();
        assert!(!m.devices.net.idle_wait(Duration::from_millis(30)), "nothing came");
        assert!(start.elapsed() >= Duration::from_millis(29), "no datagram: the whole wait");
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            peer.send_to(&frame(14, 60), to).unwrap();
        });
        let start = Instant::now();
        assert!(m.devices.net.idle_wait(Duration::from_secs(5)), "it says the datagram ended it");
        assert!(start.elapsed() < Duration::from_secs(2), "woken by the datagram");
        sender.join().unwrap();
    }

    // The whole path: a guest asleep in WFI, with no timer to wake it, takes
    // the interrupt when a frame comes in, and its handler halts. The run
    // loop must sleep on the socket: a plain sleep takes the frame too, at
    // the next service point within its 4 ms cap, so the test counts the
    // sleeps a frame ended. A frame that lands in the microseconds between
    // two sleeps is taken without ending one, so up to three machines try,
    // each sending at another point of the 4 ms cycle; a plain sleep never
    // counts one.
    #[test]
    fn an_idle_guest_wakes_for_a_frame() {
        const EI: u32 = 0x1E << 26;
        const WFI: u32 = 0x21 << 26;
        const JMP_BACK: u32 = (0x0D << 26) | (0x3FF_FFFC); // to the WFI before it
        const HALT: u32 = 0x3F << 26;
        let woken = (0..3u64).any(|attempt| {
            let peer = socket();
            let mut m = machine_talking_to(&peer);
            m.enable_io_stats();
            m.set_timer_interval(0);
            m.load_program(&[EI, WFI, JMP_BACK], 0);
            m.load_program(&[HALT], 0x100);
            m.bus_write_physical(IRQ_VECTOR_ADDR, 0x100);
            let to = address(&m);
            let sender = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30 + 3 * attempt));
                peer.send_to(&frame(15, 60), to).unwrap();
            });
            m.run_for(Duration::from_secs(5)).unwrap();
            sender.join().unwrap();
            assert!(m.cpu.halted, "the handler ran");
            assert_eq!(m.interrupts.cause, IRQ_CAUSE_NET);
            assert_eq!(m.bus_read_physical(NET_LEN_ADDR), 60);
            m.io_stats.as_ref().unwrap().wfi_net_wakes > 0
        });
        assert!(woken, "no frame ended an idle sleep: the run loop does not sleep on the socket");
    }

    // Two machines wired to each other on ephemeral ports trade a hundred
    // frames each way, ten at a time, every one a different length and
    // content: none lost, reordered, cut or merged.
    #[test]
    fn two_machines_exchange_a_hundred_frames_each_way() {
        let (socket_a, socket_b) = (socket(), socket());
        let (addr_a, addr_b) = (socket_a.local_addr().unwrap(), socket_b.local_addr().unwrap());
        let mut a = Machine::new(false, true);
        let mut b = Machine::new(false, true);
        a.devices.net = NetDevice::on_socket(socket_a, &config(addr_a, addr_b)).unwrap();
        b.devices.net = NetDevice::on_socket(socket_b, &config(addr_b, addr_a)).unwrap();
        let length = |i: u32| 14 + (i as usize * 97) % (NET_MAX_FRAME - 13);
        for round in 0..10u32 {
            for i in round * 10..round * 10 + 10 {
                for (m, seed) in [(&mut a, i), (&mut b, 1000 + i)] {
                    let sent = frame(seed, length(seed));
                    write_ram(m, BUFFER, &sent);
                    let status = command(m, NET_CMD_TX, BUFFER, sent.len() as u32);
                    assert_eq!(status, NET_STATUS_LINK_UP, "frame {seed}");
                }
            }
            for (m, base) in [(&mut a, 1000), (&mut b, 0)] {
                service_until_queued(m, 10);
                for i in round * 10..round * 10 + 10 {
                    let expected = frame(base + i, length(base + i));
                    assert_eq!(m.bus_read_physical(NET_LEN_ADDR), expected.len() as u32);
                    assert_eq!(command(m, NET_CMD_RX, 0x8000, 1518) & NET_STATUS_ERROR, 0);
                    assert_eq!(ram(m, 0x8000, expected.len()), expected, "frame {}", base + i);
                }
                assert_eq!(m.bus_read_physical(NET_STATUS_ADDR), NET_STATUS_LINK_UP, "all taken");
            }
        }
        let (ca, cb) = (a.devices.net.counters, b.devices.net.counters);
        assert_eq!((ca.tx_frames, ca.rx_frames, cb.tx_frames, cb.rx_frames), (100, 100, 100, 100));
        assert_eq!((ca.tx_bytes, ca.rx_bytes), (cb.rx_bytes, cb.tx_bytes));
        assert_eq!(ca.rx_overrun_drops + cb.rx_overrun_drops, 0);
    }
}
