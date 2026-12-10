use std::env;
use std::net::{IpAddr, SocketAddr};

#[derive(Default)]
pub struct Args {
    pub input_file: String,
    pub output_file: Option<String>,
    pub log_dir: Option<String>,
    // Data register index from --reg, validated while parsing.
    pub target_reg: Option<usize>,
    pub verbose: bool,
    pub trace: bool,
    pub break_addr: Option<u32>,
    pub step_count: Option<u64>,
    pub print_regs: bool,
    pub mem_range: Option<(u32, u32)>,
    pub headless: bool,
    // MYOS-004: run headless and drive the machine from JSON Lines commands on
    // stdin instead of executing to completion. See control_stdio.rs.
    pub control_stdio: bool,
    pub disk_file: Option<String>,
    // When set, collect an instruction-level profile and write it as JSON here.
    pub profile_out: Option<String>,
    // When set, record the frame timeline and write it here as a Chrome trace.
    pub timeline_out: Option<String>,
    // The kernel word holding the current thread, so the profile keeps one call
    // stack per thread. The name comes from the kernel's symbol map.
    pub profile_thread_var: Option<u32>,
    pub timer_interval: Option<u64>,
    // Report wall-clock time spent in each host display/input layer at exit.
    pub io_stats: bool,
    // Write the first 64 KB of RAM to memory_dump.txt when the run ends.
    pub memory_dump: bool,
    // Save the displayed frame here when the run ends (after --step, a halt,
    // or the window closing). PNG or PPM by extension.
    pub screenshot: Option<String>,
    // The window's title, so two machines side by side can be told apart.
    pub title: Option<String>,
    // MyNet's UDP backend (machine/net.rs): this machine's socket and the
    // one it sends to and accepts from. Both or neither.
    pub net_bind: Option<SocketAddr>,
    pub net_peer: Option<SocketAddr>,
    // The NIC's address; without it, 02:00:00:00 and the bind port.
    pub net_mac: Option<[u8; 6]>,
    // Write every frame sent and received to this pcap file.
    pub net_pcap: Option<String>,
}

impl Args {
    /// True when the user asked to inspect the run; such runs print only what
    /// was requested, not the default end-of-run reports.
    pub fn debug_mode(&self) -> bool {
        self.trace
            || self.break_addr.is_some()
            || self.step_count.is_some()
            || self.print_regs
            || self.mem_range.is_some()
    }
}

/// Reads a decimal or 0x-prefixed hex number for `option_name`. Anything that
/// is not a number or does not fit in `T` (u32 or u64) is an error.
fn parse_number<T: TryFrom<u64>>(raw: &str, option_name: &str) -> Result<T, String> {
    let parsed = match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => raw.parse::<u64>().ok(),
    };
    let bits = 8 * std::mem::size_of::<T>();
    parsed
        .and_then(|value| T::try_from(value).ok())
        .ok_or_else(|| format!("{option_name} expects a valid u{bits} value, got '{raw}'"))
}

/// Reads an `ip:port` address such as `127.0.0.1:9001` or `[::1]:9001`.
fn parse_socket_address(raw: &str, option_name: &str) -> Result<SocketAddr, String> {
    raw.parse().map_err(|_| {
        format!("{option_name} expects an ip:port address like 127.0.0.1:9001, got '{raw}'")
    })
}

/// Reads a MAC address written `02:00:00:00:00:01`. A multicast address,
/// broadcast among them, names no one machine, and all zeros is what a
/// machine without a network reads, so neither can be a NIC's.
fn parse_mac(raw: &str) -> Result<[u8; 6], String> {
    let parts: Vec<&str> = raw.split(':').collect();
    let mut mac = [0u8; 6];
    let well_formed = parts.len() == 6
        && parts.iter().zip(mac.iter_mut()).all(|(part, byte)| {
            part.len() == 2
                && part.bytes().all(|digit| digit.is_ascii_hexdigit())
                && u8::from_str_radix(part, 16).map(|value| *byte = value).is_ok()
        });
    if !well_formed {
        return Err(format!(
            "--net-mac expects six hex bytes like 02:00:00:00:00:01, got '{raw}'"
        ));
    }
    if mac[0] & 1 != 0 || mac == [0; 6] {
        return Err(format!(
            "--net-mac must be a unicast address other than all zeros, got '{raw}'"
        ));
    }
    Ok(mac)
}

/// The network flags make sense only together: a socket needs a peer to send
/// to, and a MAC or a capture without a socket would never be used.
fn check_network(args: &Args) -> Result<(), String> {
    match (args.net_bind, args.net_peer) {
        (Some(bind), Some(peer)) => {
            if bind.is_ipv4() != peer.is_ipv4() {
                return Err(
                    "--net-udp-bind and --net-udp-peer must both be IPv4 or both IPv6".to_string(),
                );
            }
            // Datagrams never come from such an address, so none would be let
            // in. A broadcast or multicast address names a group, not one
            // host, and the host refuses a send to the broadcast address. A
            // peer that is the bind address itself is a loopback plug: the
            // guest hears its own frames.
            let group = match peer.ip() {
                IpAddr::V4(ip) => ip.is_broadcast() || ip.is_multicast(),
                IpAddr::V6(ip) => ip.is_multicast(),
            };
            if peer.port() == 0 || peer.ip().is_unspecified() || group {
                return Err(format!(
                    "--net-udp-peer must name a host and a port, got '{peer}'"
                ));
            }
            Ok(())
        }
        (Some(_), None) => Err("--net-udp-bind needs --net-udp-peer as well".to_string()),
        (None, Some(_)) => Err("--net-udp-peer needs --net-udp-bind as well".to_string()),
        (None, None) if args.net_mac.is_some() || args.net_pcap.is_some() => Err(
            "--net-mac and --net-pcap need --net-udp-bind and --net-udp-peer".to_string(),
        ),
        (None, None) => Ok(()),
    }
}

fn parse_register_name(raw: &str) -> Result<usize, String> {
    match raw.as_bytes() {
        [b'R', digit @ b'0'..=b'7'] => Ok((digit - b'0') as usize),
        _ => Err(format!("Invalid register name: {}", raw)),
    }
}

/// The value that must follow `flag`; without one, says the flag requires `hint`.
fn next_value(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
    hint: &str,
) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} requires {hint}"))
}

pub fn parse_args() -> Result<Args, String> {
    parse_arg_list(env::args().skip(1))
}

fn parse_arg_list(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args::default();

    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "-i" | "--in" => {
                args.input_file = next_value(&mut argv, "-i/--in", "a filename argument")?;
            }
            "-o" | "--out" => {
                args.output_file = Some(next_value(&mut argv, "-o/--out", "a filename argument")?);
            }
            "--log-dir" => {
                args.log_dir = Some(next_value(&mut argv, "--log-dir", "a directory argument")?);
            }
            "--reg" => {
                let raw = next_value(&mut argv, "--reg", "a register name like R0..R7")?;
                args.target_reg = Some(parse_register_name(&raw)?);
            }
            "-v" | "--verbose" => args.verbose = true,
            "--trace" => args.trace = true,
            "--break" => {
                let raw = next_value(&mut argv, "--break", "an address like 0x40")?;
                args.break_addr = Some(parse_number(&raw, "--break")?);
            }
            "--step" => {
                let raw = next_value(&mut argv, "--step", "a count like 10")?;
                args.step_count = Some(parse_number(&raw, "--step")?);
            }
            "--regs" => args.print_regs = true,
            "--screenshot" => {
                args.screenshot = Some(next_value(
                    &mut argv,
                    "--screenshot",
                    "a file path (.png or .ppm)",
                )?);
            }
            "--mem" => {
                let start_raw = next_value(&mut argv, "--mem", "<addr> <len>")?;
                let len_raw = next_value(&mut argv, "--mem", "<addr> <len>")?;
                args.mem_range = Some((
                    parse_number(&start_raw, "--mem")?,
                    parse_number(&len_raw, "--mem")?,
                ));
            }
            "--headless" => args.headless = true,
            "--control-stdio" => {
                // Implies --headless: there is no window to drive by hand once
                // a client is talking to the machine over stdio.
                args.headless = true;
                args.control_stdio = true;
            }
            "--memory-dump" => args.memory_dump = true,
            "--io-stats" => args.io_stats = true,
            "--disk" => {
                args.disk_file = Some(next_value(&mut argv, "--disk", "a disk image path")?);
            }
            "--profile-thread-var" => {
                let raw = next_value(
                    &mut argv,
                    "--profile-thread-var",
                    "an address like 0x1D7E14",
                )?;
                args.profile_thread_var = Some(parse_number(&raw, "--profile-thread-var")?);
            }
            "--timeline" => {
                args.timeline_out = Some(next_value(&mut argv, "--timeline", "an output JSON path")?);
            }
            "--profile" => {
                args.profile_out = Some(next_value(&mut argv, "--profile", "an output JSON path")?);
            }
            "--timer-interval" => {
                let raw = next_value(&mut argv, "--timer-interval", "a microsecond count")?;
                args.timer_interval = Some(parse_number(&raw, "--timer-interval")?);
            }
            "--title" => {
                args.title = Some(next_value(&mut argv, "--title", "a window title")?);
            }
            "--net-udp-bind" => {
                let raw = next_value(&mut argv, "--net-udp-bind", "a local ip:port")?;
                args.net_bind = Some(parse_socket_address(&raw, "--net-udp-bind")?);
            }
            "--net-udp-peer" => {
                let raw = next_value(&mut argv, "--net-udp-peer", "the peer's ip:port")?;
                args.net_peer = Some(parse_socket_address(&raw, "--net-udp-peer")?);
            }
            "--net-mac" => {
                let raw = next_value(&mut argv, "--net-mac", "a MAC address like 02:00:00:00:00:01")?;
                args.net_mac = Some(parse_mac(&raw)?);
            }
            "--net-pcap" => {
                args.net_pcap = Some(next_value(&mut argv, "--net-pcap", "an output pcap path")?);
            }
            _ => {
                return Err(format!("Unknown option: {}", arg));
            }
        }
    }

    if args.input_file.is_empty() {
        return Err("Usage: myemulator -i <binary_file> [-o <output_file>]".to_string());
    }
    check_network(&args)?;

    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::{parse_arg_list, parse_mac, parse_register_name, Args};

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_arg_list(args.iter().map(|arg| arg.to_string()))
    }

    fn rejection(args: &[&str]) -> String {
        parse(args).err().expect("the arguments should be rejected")
    }

    #[test]
    fn register_names_cover_r0_to_r7_only() {
        assert_eq!(parse_register_name("R0"), Ok(0));
        assert_eq!(parse_register_name("R7"), Ok(7));
        for invalid in ["", "R", "R8", "R10", "r1", "SP"] {
            assert_eq!(
                parse_register_name(invalid),
                Err(format!("Invalid register name: {}", invalid))
            );
        }
        assert_eq!(rejection(&["--reg", "R8"]), "Invalid register name: R8");
    }

    #[test]
    fn an_option_missing_its_value_says_what_it_needs() {
        for (flag, message) in [
            ("-i", "-i/--in requires a filename argument"),
            ("--in", "-i/--in requires a filename argument"),
            ("-o", "-o/--out requires a filename argument"),
            ("--out", "-o/--out requires a filename argument"),
            ("--log-dir", "--log-dir requires a directory argument"),
            ("--reg", "--reg requires a register name like R0..R7"),
            ("--break", "--break requires an address like 0x40"),
            ("--step", "--step requires a count like 10"),
            (
                "--screenshot",
                "--screenshot requires a file path (.png or .ppm)",
            ),
            ("--mem", "--mem requires <addr> <len>"),
            ("--disk", "--disk requires a disk image path"),
            (
                "--profile-thread-var",
                "--profile-thread-var requires an address like 0x1D7E14",
            ),
            ("--profile", "--profile requires an output JSON path"),
            ("--timeline", "--timeline requires an output JSON path"),
            (
                "--timer-interval",
                "--timer-interval requires a microsecond count",
            ),
            ("--title", "--title requires a window title"),
            ("--net-udp-bind", "--net-udp-bind requires a local ip:port"),
            ("--net-udp-peer", "--net-udp-peer requires the peer's ip:port"),
            (
                "--net-mac",
                "--net-mac requires a MAC address like 02:00:00:00:00:01",
            ),
            ("--net-pcap", "--net-pcap requires an output pcap path"),
        ] {
            assert_eq!(rejection(&["-i", "a.mbin", flag]), message);
        }
        assert_eq!(rejection(&["--mem", "zz"]), "--mem requires <addr> <len>");
    }

    #[test]
    fn numbers_are_decimal_or_hex_and_must_fit_their_option() {
        let args = parse(&[
            "-i",
            "a.mbin",
            "--break",
            "0x40",
            "--step",
            "18446744073709551615",
            "--mem",
            "0X10",
            "+8",
            "--profile-thread-var",
            "4294967295",
            "--timer-interval",
            "0x3e8",
        ])
        .unwrap();
        assert_eq!(args.break_addr, Some(0x40));
        assert_eq!(args.step_count, Some(u64::MAX));
        assert_eq!(args.mem_range, Some((0x10, 8)));
        assert_eq!(args.profile_thread_var, Some(u32::MAX));
        assert_eq!(args.timer_interval, Some(1000));

        for (args, message) in [
            (
                &["--break", "zz"][..],
                "--break expects a valid u32 value, got 'zz'",
            ),
            (
                &["--break", "0x100000000"],
                "--break expects a valid u32 value, got '0x100000000'",
            ),
            (
                &["--break", "0x"],
                "--break expects a valid u32 value, got '0x'",
            ),
            (
                &["--step", "-1"],
                "--step expects a valid u64 value, got '-1'",
            ),
            (
                &["--step", "18446744073709551616"],
                "--step expects a valid u64 value, got '18446744073709551616'",
            ),
            (
                &["--mem", "zz", "1"],
                "--mem expects a valid u32 value, got 'zz'",
            ),
            (
                &["--mem", "0", "4294967296"],
                "--mem expects a valid u32 value, got '4294967296'",
            ),
            (
                &["--profile-thread-var", "x"],
                "--profile-thread-var expects a valid u32 value, got 'x'",
            ),
            (
                &["--timer-interval", "1e3"],
                "--timer-interval expects a valid u64 value, got '1e3'",
            ),
        ] {
            assert_eq!(rejection(args), message);
        }
    }

    #[test]
    fn unknown_options_and_a_missing_input_are_rejected() {
        let usage = "Usage: myemulator -i <binary_file> [-o <output_file>]";
        assert_eq!(rejection(&[]), usage);
        assert_eq!(rejection(&["-i", ""]), usage);
        assert_eq!(rejection(&["-o", "out.txt"]), usage);
        assert_eq!(rejection(&["--bogus", "-i"]), "Unknown option: --bogus");
    }

    #[test]
    fn network_flags_parse_and_come_as_a_pair() {
        let args = parse(&[
            "-i",
            "a.mbin",
            "--net-udp-bind",
            "127.0.0.1:9001",
            "--net-udp-peer",
            "127.0.0.1:9002",
            "--net-mac",
            "02:00:00:00:0A:fe",
            "--net-pcap",
            "a.pcap",
            "--title",
            "MyComputer A 10.0.0.1",
        ])
        .unwrap();
        assert_eq!(args.net_bind, Some("127.0.0.1:9001".parse().unwrap()));
        assert_eq!(args.net_peer, Some("127.0.0.1:9002".parse().unwrap()));
        assert_eq!(args.net_mac, Some([2, 0, 0, 0, 0x0a, 0xfe]));
        assert_eq!(args.net_pcap.as_deref(), Some("a.pcap"));
        assert_eq!(args.title.as_deref(), Some("MyComputer A 10.0.0.1"));
        let v6 = parse(&["-i", "a", "--net-udp-bind", "[::1]:0", "--net-udp-peer", "[::1]:9"]);
        assert_eq!(v6.unwrap().net_peer, Some("[::1]:9".parse().unwrap()));
        // A peer that is the bind address itself: a loopback plug.
        let plug = parse(&["-i", "a", "--net-udp-bind", "127.0.0.1:9001", "--net-udp-peer", "127.0.0.1:9001"]);
        assert_eq!(plug.unwrap().net_peer, Some("127.0.0.1:9001".parse().unwrap()));
        // Without any network flag the network stays off.
        let off = parse(&["-i", "a.mbin"]).unwrap();
        assert!(off.net_bind.is_none() && off.net_peer.is_none() && off.title.is_none());

        let bind = ["-i", "a", "--net-udp-bind", "127.0.0.1:9001"];
        let peer = ["-i", "a", "--net-udp-peer", "127.0.0.1:9002"];
        assert_eq!(rejection(&bind), "--net-udp-bind needs --net-udp-peer as well");
        assert_eq!(rejection(&peer), "--net-udp-peer needs --net-udp-bind as well");
        for extra in [&["--net-mac", "02:00:00:00:00:01"][..], &["--net-pcap", "a.pcap"]] {
            let args: Vec<&str> = ["-i", "a"].iter().chain(extra).copied().collect();
            assert_eq!(
                rejection(&args),
                "--net-mac and --net-pcap need --net-udp-bind and --net-udp-peer"
            );
        }
        for (bind, peer, message) in [
            (
                "127.0.0.1:9001",
                "[::1]:9002",
                "--net-udp-bind and --net-udp-peer must both be IPv4 or both IPv6",
            ),
            (
                "127.0.0.1:9001",
                "127.0.0.1:0",
                "--net-udp-peer must name a host and a port, got '127.0.0.1:0'",
            ),
            (
                "0.0.0.0:9001",
                "0.0.0.0:9002",
                "--net-udp-peer must name a host and a port, got '0.0.0.0:9002'",
            ),
            (
                "127.0.0.1:9001",
                "255.255.255.255:9002",
                "--net-udp-peer must name a host and a port, got '255.255.255.255:9002'",
            ),
            (
                "127.0.0.1:9001",
                "224.0.0.1:9002",
                "--net-udp-peer must name a host and a port, got '224.0.0.1:9002'",
            ),
            (
                "[::1]:9001",
                "[ff02::1]:9002",
                "--net-udp-peer must name a host and a port, got '[ff02::1]:9002'",
            ),
            (
                "localhost:9001",
                "127.0.0.1:9002",
                "--net-udp-bind expects an ip:port address like 127.0.0.1:9001, got 'localhost:9001'",
            ),
            (
                "127.0.0.1:9001",
                "127.0.0.1",
                "--net-udp-peer expects an ip:port address like 127.0.0.1:9001, got '127.0.0.1'",
            ),
        ] {
            let args = ["-i", "a", "--net-udp-bind", bind, "--net-udp-peer", peer];
            assert_eq!(rejection(&args), message);
        }
    }

    #[test]
    fn a_mac_is_six_hex_bytes_naming_one_machine() {
        assert_eq!(parse_mac("02:00:00:00:00:01"), Ok([2, 0, 0, 0, 0, 1]));
        assert_eq!(parse_mac("AA:bb:cc:DD:ee:F0"), Ok([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xf0]));
        for malformed in [
            "",
            "02:00:00:00:00",
            "02:00:00:00:00:01:02",
            "2:00:00:00:00:01",
            "02:00:00:00:00:+1",
            "02-00-00-00-00-01",
            "02:00:00:00:00:0g",
        ] {
            assert_eq!(
                parse_mac(malformed),
                Err(format!(
                    "--net-mac expects six hex bytes like 02:00:00:00:00:01, got '{malformed}'"
                ))
            );
        }
        for not_one_machine in ["01:00:5e:00:00:01", "ff:ff:ff:ff:ff:ff", "00:00:00:00:00:00"] {
            assert_eq!(
                parse_mac(not_one_machine),
                Err(format!(
                    "--net-mac must be a unicast address other than all zeros, got '{not_one_machine}'"
                ))
            );
        }
    }

    #[test]
    fn flags_set_their_fields_and_control_stdio_implies_headless() {
        let args = parse(&["--in", "a.mbin", "--control-stdio", "--regs", "-v"]).unwrap();
        assert_eq!(args.input_file, "a.mbin");
        assert!(args.control_stdio && args.headless && args.print_regs && args.verbose);
        assert!(args.output_file.is_none() && args.step_count.is_none());
    }
}
