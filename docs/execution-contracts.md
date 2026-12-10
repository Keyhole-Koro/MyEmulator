# CPU, memory and device contracts

## Ownership

`Machine` is a facade that connects five independently named state domains:
`cpu::Cpu` (architectural registers/execution state), `GuestMemory` (RAM, ROM,
MMIO backing registers and MMU), `Devices` (guest-visible display, serial,
keyboard, mouse, timer, SSD and the MyNet NIC), `InterruptController` (causes, pending work
and IRQ diagnostics), and `ExecutionState` (host-only tracing, profiling and
service cadence). `DisplayDevice` owns guest-visible framebuffers and cursor
state; `HostDisplay` owns the window, host input queue and presentation timing.
Host display work runs at service points, never as a side effect of
`DISPLAY_SWAP`.

The memory bus is the only address-decoding boundary. `CpuBus` is the narrow
CPU-facing contract for word/byte loads and stores; it translates virtual
addresses then validates complete accesses before mutation. Physical methods
dispatch RAM/ROM/VRAM/MMIO. Device polling raises causes via
`InterruptController`, and W1C acknowledgement is also performed there. This
keeps device state, address policy and interrupt latching from being implicit
properties of one catch-all `Machine` struct.

Both normal execution and control-stdio use `run_loop()` and `step()`. A step
delivers a pending interrupt/trap, checks the actual execution PC for a
breakpoint, fetches, executes, then records retirement/profiling. Trace and
profiling PCs therefore refer to the executed instruction, including IRQ entry.
Device poll cadence persists across short control-stdio execution budgets.

## Registers and exceptions

Every guest instruction that writes SR is privileged. Destination validation
precedes operand reads, including consuming MMIO reads and POP. Internal IRQ
entry/IRET use a separate SR restoration path. All SR reads compose the live
condition flags; restoration updates the mode, IE and condition flags together.

CPU virtual memory access returns `Result<_, MmuFault>`; instruction execution
returns `CpuError`, separating guest faults from fatal emulator errors. A
faulting LD/LDB leaves destination registers and flags unchanged. PUSH/POP and
IRET validate their complete RAM access before changing SP. IRQ entry validates
both frame words with kernel permissions before changing SP/KERNEL_SP or RAM.
An unusable interrupt stack is a fatal double-fault diagnostic.

Page/access/privilege faults save the faulting instruction's PC. SYSCALL saves
the next PC. Faults do not count as retired instructions. Execution budgets count
attempts as well as successful instructions, so repeated faults cannot evade a
step limit. A/D page-table metadata can change during a failed access; guest
data memory and architectural instruction results are not partially committed.

Synchronous traps have a pending latch separate from asynchronous IRQ pending
state. They bypass IE, and the latch is consumed on entry. Cause bits remain
visible until W1C acknowledgement but do not themselves repeatedly trigger a
synchronous exception. A synchronous trap without a valid, nonzero, aligned
RAM vector terminates with an error; an asynchronous IRQ waits for a vector.

## Translation and access widths

PDE Valid/User bits gate a subtree. Write/Execute permissions are leaf PTE
permissions; PDE W/X are ignored (preserving the existing MyKernel page-table
format). Effective User permission is PDE.User AND PTE.User. The TLB caches this
effective permission separately from the raw PTE used for A/D updates. Access
decisions must be identical on a page-table walk and a TLB hit.

RAM words are big-endian and may be unaligned. Accesses crossing a virtual page
boundary translate each page. Stores preflight all pages/physical ranges before
writing any data. Address overflow, writes crossing out of RAM into ROM, and
unsupported physical accesses raise an access/page fault with the attempted
read/write/execute status. Instruction fetch and stack words must be aligned.

MMIO word accesses must be aligned, except the legacy UART LSR at `0x24000005`.
Byte accesses are supported only by UART TX/RX/LSR and the automation bridge.
Other MMIO byte accesses and instruction fetches from MMIO fault. A word access
never decomposes into multiple MMIO operations. Physical debugger reads peek;
guest CPU reads can consume RX data.

## SSD DMA

SSD_ADDR is a physical RAM address in both transfer directions. The SSD accepts
only `Ram`, not the CPU bus: DMA cannot invoke MMIO or depend on the active page
directory or CPU mode. The entire 64 KiB range and disk block are validated
before I/O; overflow and RAM-boundary violations report ERROR and completion IRQ
without changing guest data RAM or disk contents.

CMD snapshots command, block and physical address. BLOCK/ADDR writes during BUSY
configure a future command. Additional CMD writes during BUSY are ignored and
leave the original operation and BUSY status intact. Disabled/invalid commands
while idle report ERROR immediately without scheduling a completion IRQ.
Host file I/O occurs synchronously at the next device service point.
Oversized existing disk images are rejected, never truncated to capacity.

## MyNet

MyNet is a point-to-point virtual Ethernet NIC (`src/machine/net.rs`). Each
frame, from the destination MAC to the end of the payload (no preamble, no
FCS), is the payload of one host UDP datagram sent to the one configured peer.
Without `--net-udp-bind` and `--net-udp-peer` the device is disabled. Nothing
else about the machine changes; the four registers below read as follows:
LINK_UP is 0, the RX FIFO stays empty, TX and RX fail with ERROR, and MAC
writes six zero bytes.

| Address | Register | Access |
| --- | --- | --- |
| `0x24000130` | `NET_CMD`: 1 = TX, 2 = RX, 3 = MAC, anything else sets ERROR; reads 0 | write word |
| `0x24000134` | `NET_STATUS`: bit0 LINK_UP, bit1 RX_READY, bit2 RX_OVERRUN (sticky), bit3 ERROR (sticky); writing 1s clears bits 2 and 3, writes to bits 0 and 1 do nothing | read / W1C word |
| `0x24000138` | `NET_ADDR`: the physical RAM address for the next command | read/write word |
| `0x2400013C` | `NET_LEN`: write the TX length or the RX buffer's capacity; read the length of the frame at the head of the RX FIFO, 0 when it is empty | read/write word |

Every command completes inside its `NET_CMD` write, so there is no busy state.
A command that fails sets ERROR and changes nothing else: no frame is sent or
popped and no RAM is written.

- TX sends the `NET_LEN` bytes at `NET_ADDR` as one datagram. The link must be
  up, `14 <= LEN <= 1518` and the range inside RAM; a send the host refuses or
  cuts short also sets ERROR. A sent frame raises no interrupt.
- RX copies the frame at the head of the FIFO to `NET_ADDR` and pops it. The
  FIFO must not be empty, the frame must fit in `LEN` bytes and all `LEN` bytes
  at `NET_ADDR` must be RAM; otherwise the frame stays at the head. A guest
  drops a frame by copying it to a scratch buffer; MyOS instead leaves frames
  in the FIFO while its ring is full, so a full FIFO drops the newest.
- MAC writes the six bytes of the MAC address to `NET_ADDR`.

DMA uses physical RAM addresses only, as the SSD does: never VRAM or MMIO,
never through the MMU, and a range that overflows is refused. RX_OVERRUN and
ERROR stay set until the guest writes them back; a later successful command
does not clear them. The registers are words only: byte accesses fault.

Every frame that enters the RX FIFO raises `IRQ_CAUSE_NET` (bit 10), whether or
not the FIFO was empty. A handler that acknowledges the cause and then drains
until RX_READY clears therefore loses no frame, since one that arrives after
the acknowledgement raises the cause again; nothing re-raises it for frames
already queued.

The host side is a nonblocking `UdpSocket` with no thread of its own. At each
device service point (every 1000 instructions, and each wakeup while idle) the
device takes up to 32 datagrams. Datagrams from any address but the peer, of 0
bytes or of more than 1518 bytes are dropped and counted; frames shorter than
14 bytes are queued for the guest to judge. The FIFO holds 32 frames, and a
frame that arrives while it is full is dropped and sets RX_OVERRUN. While the
CPU waits in WFI the run loop sleeps on the socket as well as on the timer
(`poll(2)`), so a tickless guest wakes for a frame at once; the part of a wait
under 1 ms is slept plainly, so a frame waits at most that long.

The peer must name one host and a port: port 0 and an unspecified, broadcast
or multicast address are refused at startup, since no datagram comes from
one. A peer equal to the bind address is a loopback plug: the guest hears its
own frames.

`--net-mac` sets the address; without it the device uses `02:00:00:00:HH:LL`,
where `HHLL` is the bind port. Two machines bound to the same port number (on
two hosts, or on two loopback addresses) would share that address, so they
need `--net-mac`. MyOS calls itself 10.0.0.N, where N is the last byte of the
MAC, so two MyOS machines need MACs whose last bytes differ and are neither
00 nor ff (MyOS takes no address from those). At exit, when the network is
enabled, the device's counters go to stderr, also when the run ends in an
error: frames and bytes each way, drops by reason, refused commands and socket
errors (in control-stdio mode, once stdin closes).
`--net-pcap` writes every frame sent and every frame queued to a classic pcap
file (LINKTYPE_ETHERNET, the host's wall clock to the microsecond), each record
as it happens, so `tcpdump -r` reads it while the machine runs.

## Timer

The timer ticks every `--timer-interval` microseconds (1000 by default) of
wall-clock time, and each tick raises `IRQ_CAUSE_TIMER`. While the CPU executes,
a tick also waits until the guest has retired `MIN_INSTRS_PER_TICK`
instructions since the last one, so a slow host delays ticks but never starves
the guest.

| Address | Register | Access |
| --- | --- | --- |
| `0x24000088` | read: the clock; write: a clock value to interrupt next at | read/write word |

The register is a clock of 256 units a tick: the ticks so far, held back or not,
in the high 24 bits, and how far the current tick has got in the low 8. It
wraps at 2^24 ticks (4.6 hours at the default 1 ms). A tick that is due but not
yet counted holds the clock at the tick's last unit, so the clock never runs
backwards. A guest that reads it as it switches threads knows each one's time
to 1/256 of a tick.

Writing clock value `T` holds the interrupts back until the first tick at or
after `T`: the ticks before it are counted without interrupting, all at once,
and that tick interrupts; from then on every tick interrupts again. Writing 0,
or a value no later than the next tick, means every tick, and so does one more
than 2^23 ticks ahead, which the 24 bits cannot tell from one in the past. A
guest with nothing to do before a deadline writes it and waits in WFI; the host
thread then sleeps through the held ticks too. A gap of more than 32 periods
between services (a debugger pause, a control-stdio client between requests)
counts as one tick, as the periodic resync does.

## Board display geometry

`config/hardware.conf` is the authoritative board configuration. `build.rs`
validates it and generates Rust dimensions; it does not read MyOS source.
The framebuffer must fit in the 16 MiB VRAM aperture.

| Address | Register | Access |
| --- | --- | --- |
| `0x240000D0` | display width in pixels | read-only word |
| `0x240000D4` | display height in pixels | read-only word |

MyOS reads these registers through `display_config.mln`. MyKernel maps the full
16 MiB aperture, so a resolution change does not require editing OS constants.
MyOS using these registers requires an emulator implementing this interface.

## Verification

`cargo test --locked` covers SR destination checks, cold/warm TLB permissions,
fault repair/retry, syscall return PC, atomic stack frames, cross-page accesses,
MMIO widths, DMA validation/latching, short execution budgets and IRQ debugging,
and MyNet: its registers, FIFO, drops, capture, a guest woken from WFI by a
frame, two devices trading frames, and two `myemu` processes doing the same
over `--control-stdio` (`tests/net_two_machines.rs`).
The workspace QA suites additionally exercise MMU, scheduling, processes,
serial/input and graphics from guest MyLang programs.
