//! An ordered log of what ran, for replaying one stretch of a running system:
//! entries to and exits from watched functions, interrupts with their cause,
//! the returns from them, thread switches, the frames the guest presented, and
//! the control requests that let the guest run. The profiler feeds it from its
//! call stacks, so a trace sees exactly the calls and returns the profile does.
//! Asked to, it also keeps a part of the screen as each frame showed it.
//!
//! An event is stamped with the instructions retired so far, which orders
//! events exactly, and with the timer's clock (ticks << 8 plus how far the
//! current tick has got), the unit the kernel charges CPU time in.
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use serde_json::{json, Value};

/// What a trace records, given by trace.start.
#[derive(Clone)]
pub struct TraceOptions {
    /// Function entry PCs watched in any address space.
    pub pcs: HashSet<u32>,
    /// Function entry PCs watched in one address space only: (space, pc).
    pub spaced: HashSet<(u32, u32)>,
    /// Every call, whatever the lists say.
    pub all: bool,
    /// Interrupts, the returns from them, and thread switches.
    pub interrupts: bool,
    /// The most events kept. The log stops there and says it was cut short.
    pub limit: usize,
    /// The part of the screen to keep a picture of at each swap, if any.
    pub frames: Option<FrameRect>,
}

/// A rectangle of the screen in pixels, from its top-left corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameRect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// The most pictures a trace keeps. A swap after that is logged without one.
pub const MAX_FRAMES: usize = 64;

/// The part of the screen a trace kept at one swap, `width` pixels a row.
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
}

impl Frame {
    /// `rect` of `screen`, which is `screen_width` pixels a row; the part of
    /// `rect` past the screen's edges is left out.
    pub fn crop(screen: &[u32], screen_width: usize, rect: FrameRect) -> Self {
        let rows = screen.len().checked_div(screen_width).unwrap_or(0);
        let (left, right) = (
            rect.x.min(screen_width),
            rect.x.saturating_add(rect.width).min(screen_width),
        );
        let (top, bottom) = (
            rect.y.min(rows),
            rect.y.saturating_add(rect.height).min(rows),
        );
        let mut pixels = Vec::with_capacity((right - left) * (bottom - top));
        for row in top..bottom {
            let start = row * screen_width;
            pixels.extend_from_slice(&screen[start + left..start + right]);
        }
        Self {
            width: right - left,
            height: bottom - top,
            pixels,
        }
    }
}

impl Default for TraceOptions {
    fn default() -> Self {
        Self {
            pcs: HashSet::new(),
            spaced: HashSet::new(),
            all: false,
            interrupts: true,
            limit: 1_000_000,
            frames: None,
        }
    }
}

impl TraceOptions {
    pub fn watches(&self, space: u32, pc: u32) -> bool {
        self.all || self.pcs.contains(&pc) || self.spaced.contains(&(space, pc))
    }
}

/// Why an interrupt vectored: the cause bits pending when it did, the trap
/// among them if an instruction raised one, and for a syscall its number (r1)
/// and first argument (r5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IrqInfo {
    /// The address space the interrupted code ran in.
    pub space: u32,
    pub cause: u32,
    pub trap: u32,
    pub syscall: Option<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceKind {
    /// A watched function was called. `pc` is its entry.
    Enter,
    /// It returned. Unwound: a frame below it returned first, so it ended
    /// without a return of its own, as frames a thread switch left do.
    Exit { unwound: bool },
    /// An interrupt or trap vectored. `pc` is the vector.
    Irq(IrqInfo),
    /// The interrupted code resumed.
    Iret { unwound: bool },
    /// The kernel's current-thread word changed; `thread` is the new value.
    Switch { from: u32 },
    /// A control request started, and with it the guest ran again.
    Request { method: String },
    /// The guest presented a frame (DISPLAY_SWAP). `frame` numbers the picture
    /// the log kept of it, when it keeps them.
    Swap { frame: Option<usize> },
}

#[derive(Clone, Debug)]
pub struct TraceEvent {
    pub retired: u64,
    pub clock: u32,
    pub thread: u32,
    pub space: u32,
    pub pc: u32,
    pub kind: TraceKind,
}

/// One thread's call stack when the trace started, outermost frame first:
/// each frame's space, entry PC and the address it returns to, which names
/// its caller even when the caller was entered before the profile saw it.
pub struct ThreadStack {
    pub thread: u32,
    pub frames: Vec<(u32, u32, u32)>,
}

/// An address space the events ran in, with the text a reader matches against
/// the built images to name its program.
pub struct SpaceText<'a> {
    pub space: u32,
    pub text_base: u32,
    pub text_sample: &'a [u8],
}

pub struct EventLog {
    pub options: TraceOptions,
    events: Vec<TraceEvent>,
    // Events before this one carry their stamp; the machine stamps the rest.
    stamped: usize,
    recording: bool,
    truncated: bool,
    started: (u64, u32),
    stacks: Vec<ThreadStack>,
    frames: Vec<Frame>,
}

impl EventLog {
    pub fn new(options: TraceOptions, stacks: Vec<ThreadStack>) -> Self {
        Self {
            options,
            events: Vec::new(),
            stamped: 0,
            recording: true,
            truncated: false,
            started: (0, 0),
            stacks,
            frames: Vec::new(),
        }
    }

    pub fn recording(&self) -> bool {
        self.recording
    }

    pub fn stop(&mut self) {
        self.recording = false;
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    #[cfg(test)]
    pub fn events(&self) -> &[TraceEvent] {
        &self.events
    }

    pub fn set_started(&mut self, retired: u64, clock: u32) {
        self.started = (retired, clock);
    }

    /// Appends an event, stamped later. False once the log is full or stopped.
    pub fn push(&mut self, thread: u32, space: u32, pc: u32, kind: TraceKind) -> bool {
        if !self.recording {
            return false;
        }
        if self.events.len() >= self.options.limit {
            self.truncated = true;
            self.recording = false;
            return false;
        }
        self.events.push(TraceEvent {
            retired: 0,
            clock: 0,
            thread,
            space,
            pc,
            kind,
        });
        true
    }

    /// Appends a swap, with a picture of the part of `screen` (`screen_width`
    /// pixels a row) the options name, while fewer than MAX_FRAMES are kept.
    pub fn push_swap(
        &mut self,
        thread: u32,
        space: u32,
        screen: &[u32],
        screen_width: usize,
    ) -> bool {
        let frame = match self.options.frames {
            Some(rect) if self.recording && self.frames.len() < MAX_FRAMES => {
                self.frames.push(Frame::crop(screen, screen_width, rect));
                Some(self.frames.len() - 1)
            }
            _ => None,
        };
        let logged = self.push(thread, space, 0, TraceKind::Swap { frame });
        if !logged && frame.is_some() {
            self.frames.pop();
        }
        logged
    }

    #[cfg(test)]
    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }

    /// Writes each kept picture to `dir` as frame-<n>.png: how many it wrote.
    pub fn write_frames(&self, dir: &Path) -> std::io::Result<usize> {
        std::fs::create_dir_all(dir)?;
        for (n, frame) in self.frames.iter().enumerate() {
            let mut out = BufWriter::new(File::create(dir.join(format!("frame-{n}.png")))?);
            super::png::write_png(&mut out, &frame.pixels, frame.width, frame.height)?;
            out.flush()?;
        }
        Ok(self.frames.len())
    }

    pub fn unstamped(&self) -> bool {
        self.stamped < self.events.len()
    }

    pub fn stamp(&mut self, retired: u64, clock: u32) {
        for event in &mut self.events[self.stamped..] {
            event.retired = retired;
            event.clock = clock;
        }
        self.stamped = self.events.len();
    }

    /// The spaces the stacks and the events from `since` on ran in, each once.
    pub fn spaces_from(&self, since: usize) -> Vec<u32> {
        let mut seen = Vec::new();
        let frames = self
            .stacks
            .iter()
            .flat_map(|stack| stack.frames.iter().map(|frame| frame.0));
        let events = self.events.iter().skip(since).map(|event| event.space);
        for space in frames.chain(events) {
            if !seen.contains(&space) {
                seen.push(space);
            }
        }
        seen
    }

    fn header(&self, spaces: &[SpaceText]) -> Vec<(&'static str, Value)> {
        let options = &self.options;
        let mut watched: Vec<Value> = options.pcs.iter().map(|pc| json!({"pc": pc})).collect();
        watched.extend(
            options
                .spaced
                .iter()
                .map(|(space, pc)| json!({"pc": pc, "space": space})),
        );
        watched.sort_by_key(|value| (value["pc"].as_u64(), value["space"].as_u64()));
        vec![
            ("format", json!(1)),
            (
                "started",
                json!({"retired": self.started.0, "clock": self.started.1}),
            ),
            ("recording", json!(self.recording)),
            ("truncated", json!(self.truncated)),
            (
                "options",
                json!({
                    "watch": watched,
                    "all": options.all,
                    "interrupts": options.interrupts,
                    "limit": options.limit,
                    "frames": options.frames.map(|rect| json!({
                        "x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height,
                    })),
                }),
            ),
            (
                "stacks",
                Value::Array(self.stacks.iter().map(stack_value).collect()),
            ),
            (
                "spaces",
                Value::Array(spaces.iter().map(space_value).collect()),
            ),
        ]
    }

    /// The log as one JSON value, holding the events from `since` on.
    pub fn to_value(&self, since: usize, spaces: &[SpaceText]) -> Value {
        let mut object = serde_json::Map::new();
        for (key, value) in self.header(spaces) {
            object.insert(key.to_string(), value);
        }
        object.insert("next".to_string(), json!(self.events.len()));
        let events = self.events.iter().skip(since).map(event_value).collect();
        object.insert("events".to_string(), Value::Array(events));
        Value::Object(object)
    }

    /// The same JSON as `to_value(0, ..)`, written an event a line, so a long
    /// log never has to be held as one value.
    pub fn write_to<W: Write>(&self, out: &mut W, spaces: &[SpaceText]) -> std::io::Result<()> {
        writeln!(out, "{{")?;
        for (key, value) in self.header(spaces) {
            writeln!(out, "  \"{key}\": {value},")?;
        }
        writeln!(out, "  \"next\": {},", self.events.len())?;
        writeln!(out, "  \"events\": [")?;
        for (i, event) in self.events.iter().enumerate() {
            let separator = if i + 1 < self.events.len() { "," } else { "" };
            writeln!(out, "    {}{separator}", event_value(event))?;
        }
        writeln!(out, "  ]")?;
        writeln!(out, "}}")
    }
}

// Thread ids are the kernel's word, read signed: -1 is none running, -2 is
// before the kernel first wrote it.
fn thread_id(thread: u32) -> i64 {
    i64::from(thread as i32)
}

fn event_value(event: &TraceEvent) -> Value {
    let mut value = json!({
        "retired": event.retired,
        "clock": event.clock,
        "thread": thread_id(event.thread),
        "space": event.space,
    });
    let fields = value.as_object_mut().expect("an object");
    // A switch, a request or a swap happens at no function.
    if !matches!(
        event.kind,
        TraceKind::Switch { .. } | TraceKind::Request { .. } | TraceKind::Swap { .. }
    ) {
        fields.insert("pc".to_string(), json!(event.pc));
    }
    let kind = match &event.kind {
        TraceKind::Enter => "enter",
        TraceKind::Exit { unwound } => {
            if *unwound {
                fields.insert("unwound".to_string(), json!(true));
            }
            "exit"
        }
        TraceKind::Irq(info) => {
            fields.insert("cause".to_string(), json!(info.cause));
            fields.insert("trap".to_string(), json!(info.trap));
            if let Some((number, argument)) = info.syscall {
                fields.insert("syscall".to_string(), json!(number));
                fields.insert("arg".to_string(), json!(argument));
            }
            "irq"
        }
        TraceKind::Iret { unwound } => {
            if *unwound {
                fields.insert("unwound".to_string(), json!(true));
            }
            "iret"
        }
        TraceKind::Switch { from } => {
            fields.insert("from".to_string(), json!(thread_id(*from)));
            "switch"
        }
        TraceKind::Request { method } => {
            fields.insert("method".to_string(), json!(method));
            "request"
        }
        TraceKind::Swap { frame } => {
            if let Some(frame) = frame {
                fields.insert("frame".to_string(), json!(frame));
            }
            "swap"
        }
    };
    fields.insert("kind".to_string(), json!(kind));
    value
}

fn stack_value(stack: &ThreadStack) -> Value {
    // A root frame returns nowhere.
    let frames: Vec<Value> = stack
        .frames
        .iter()
        .map(|&(space, pc, ret)| {
            let ret = (ret != u32::MAX).then_some(ret);
            json!({"space": space, "pc": pc, "return": ret})
        })
        .collect();
    json!({"thread": thread_id(stack.thread), "frames": frames})
}

fn space_value(space: &SpaceText) -> Value {
    let sample: String = space
        .text_sample
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    json!({"space": space.space, "text_base": space.text_base, "text_sample": sample})
}

#[cfg(test)]
mod tests {
    use super::*;

    // A 4x3 screen whose pixel at (x, y) is 10 * y + x.
    fn screen() -> Vec<u32> {
        (0..3)
            .flat_map(|y| (0..4).map(move |x| 10 * y + x))
            .collect()
    }

    #[test]
    fn a_frame_is_the_rectangle_cut_at_the_screen_edges() {
        let inside = Frame::crop(
            &screen(),
            4,
            FrameRect {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            },
        );
        assert_eq!((inside.width, inside.height), (2, 2));
        assert_eq!(inside.pixels, vec![11, 12, 21, 22]);
        let past = Frame::crop(
            &screen(),
            4,
            FrameRect {
                x: 3,
                y: 2,
                width: 5,
                height: 5,
            },
        );
        assert_eq!((past.width, past.height, past.pixels), (1, 1, vec![23]));
        let outside = Frame::crop(
            &screen(),
            4,
            FrameRect {
                x: 9,
                y: 0,
                width: 2,
                height: 2,
            },
        );
        assert_eq!((outside.width, outside.height), (0, 2));
        assert!(outside.pixels.is_empty());
    }

    #[test]
    fn a_swap_keeps_a_picture_only_when_asked_and_only_so_many() {
        let mut plain = EventLog::new(TraceOptions::default(), Vec::new());
        assert!(plain.push_swap(0, 0, &screen(), 4));
        assert_eq!(plain.events()[0].kind, TraceKind::Swap { frame: None });
        assert!(plain.frames().is_empty());

        let rect = FrameRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let options = TraceOptions {
            frames: Some(rect),
            ..TraceOptions::default()
        };
        let mut log = EventLog::new(options, Vec::new());
        for _ in 0..MAX_FRAMES + 1 {
            assert!(log.push_swap(0, 0, &screen(), 4));
        }
        assert_eq!(log.frames().len(), MAX_FRAMES);
        assert_eq!(log.events()[0].kind, TraceKind::Swap { frame: Some(0) });
        assert_eq!(
            log.events()[MAX_FRAMES].kind,
            TraceKind::Swap { frame: None }
        );

        // A swap the full log drops keeps no picture either.
        let options = TraceOptions {
            frames: Some(rect),
            limit: 1,
            ..TraceOptions::default()
        };
        let mut full = EventLog::new(options, Vec::new());
        assert!(full.push_swap(0, 0, &screen(), 4));
        assert!(!full.push_swap(0, 0, &screen(), 4));
        assert_eq!(full.frames().len(), 1);
        assert!(full.truncated());
    }
}
