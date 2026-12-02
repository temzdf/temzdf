//! The DevTools protocol over a byte stream: JSON messages each ended by a
//! NUL byte, as Chromium speaks it with `--remote-debugging-pipe`. Commands
//! carry an id their reply repeats; with sessions attached in flat mode
//! (`Target.attachToTarget` with `flatten`), a `sessionId` field tells the
//! targets' messages apart. Nothing here waits for a reply: replies come in
//! as [`Incoming::Reply`] with the id [`Conn::send`] returned.

use std::io::{self, Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use serde_json::{Value, json};

/// Sends commands: the pipe to Chromium, or a recorder in tests.
pub trait Send {
    /// Send `method` with `params` (to the target `session` is attached
    /// to, or to the browser); the id its reply will carry.
    fn send(&self, session: Option<&str>, method: &str, params: Value) -> io::Result<u64>;
}

/// The writing end of a connection: numbers the commands.
pub struct Conn<W> {
    writer: Mutex<W>,
    next: AtomicU64,
}

impl<W: Write> Conn<W> {
    pub fn new(writer: W) -> Self {
        Self { writer: Mutex::new(writer), next: AtomicU64::new(1) }
    }
}

impl<W: Write + std::marker::Send> Send for Conn<W> {
    fn send(&self, session: Option<&str>, method: &str, params: Value) -> io::Result<u64> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = Value::String(s.to_owned());
        }
        let mut bytes = serde_json::to_vec(&msg).map_err(io::Error::other)?;
        bytes.push(0);
        let mut w = self.writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        w.write_all(&bytes)?;
        w.flush()?;
        Ok(id)
    }
}

/// A screencast frame, decoded.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Rows of RGBA pixels, top first.
    pub rgba: Vec<u8>,
}

/// What a screencast frame's metadata says of the view it shows: the page
/// scale (the pinch's magnification, 1 without) and where the visual
/// viewport is in the page (CSS pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub scale: f64,
    pub x: f64,
    pub y: f64,
}

impl Default for View {
    fn default() -> Self {
        Self { scale: 1.0, x: 0.0, y: 0.0 }
    }
}

impl View {
    /// A frame's `metadata`.
    pub fn of_frame(meta: &Value) -> Self {
        let num = |k: &str| meta.get(k).and_then(Value::as_f64).filter(|v| v.is_finite());
        Self {
            scale: num("pageScaleFactor").filter(|s| *s > 0.0).unwrap_or(1.0),
            x: num("scrollOffsetX").unwrap_or(0.0),
            y: num("scrollOffsetY").unwrap_or(0.0),
        }
    }
}

/// What came from Chromium.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    /// The reply to command `id`: its result, or the error's message.
    Reply { id: u64, result: Result<Value, String> },
    /// An event (of the target attached as `session`, or the browser's).
    Event { session: Option<String>, method: String, params: Value },
    /// `Page.screencastFrame`, decoded (on the reading thread): `ack` is
    /// what `Page.screencastFrameAck` wants back once it is shown; `view`
    /// what it shows.
    Frame { session: Option<String>, ack: i64, frame: Result<Frame, String>, view: View },
    /// The stream ended (Chromium exited or closed the pipe), and why.
    Closed(String),
}

/// One message, without its NUL; `None` for what is not a message.
pub fn parse(msg: &[u8]) -> Option<Incoming> {
    let v: Value = serde_json::from_slice(msg).ok()?;
    let session = v.get("sessionId").and_then(Value::as_str).map(str::to_owned);
    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        let result = match v.get("error") {
            Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("error").to_owned()),
            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        };
        return Some(Incoming::Reply { id, result });
    }
    let method = v.get("method")?.as_str()?.to_owned();
    let params = v.get("params").cloned().unwrap_or(Value::Null);
    if method == "Page.screencastFrame" {
        let ack = params.get("sessionId").and_then(Value::as_i64).unwrap_or(0);
        let data = params.get("data").and_then(Value::as_str).unwrap_or("");
        let view = View::of_frame(&params["metadata"]);
        return Some(Incoming::Frame { session, ack, frame: decode_frame(data), view });
    }
    Some(Incoming::Event { session, method, params })
}

/// A screencast frame's `data`: base64 of a PNG.
pub fn decode_frame(data: &str) -> Result<Frame, String> {
    let png = base64::engine::general_purpose::STANDARD.decode(data).map_err(|e| format!("base64: {e}"))?;
    decode_png(&png)
}

/// A PNG as RGBA.
pub fn decode_png(bytes: &[u8]) -> Result<Frame, String> {
    let mut decoder = png::Decoder::new(io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| format!("png: {e}"))?;
    let size = reader.output_buffer_size().ok_or("png: too large")?;
    let mut buf = vec![0; size];
    let info = reader.next_frame(&mut buf).map_err(|e| format!("png: {e}"))?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf.as_chunks::<2>().0.iter().flat_map(|&[g, a]| [g, g, g, a]).collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err("png: palette left after expanding".into()),
    };
    Ok(Frame { width: info.width, height: info.height, rgba })
}

/// Read messages from `r` until it ends, giving each to `sink`; then
/// [`Incoming::Closed`].
pub fn read_loop(mut r: impl Read, sink: impl Fn(Incoming)) {
    let mut buf = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    let why = loop {
        let n = match r.read(&mut chunk) {
            Ok(0) => break "the browser closed the connection".to_owned(),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => break format!("reading from the browser: {e}"),
        };
        let start = buf.len();
        buf.extend_from_slice(&chunk[..n]);
        // Only the new bytes can hold a terminator.
        let mut from = 0;
        let mut search = start;
        while let Some(end) = buf[search..].iter().position(|&b| b == 0).map(|i| search + i) {
            if let Some(m) = parse(&buf[from..end]) {
                sink(m);
            }
            from = end + 1;
            search = from;
        }
        buf.drain(..from);
    };
    sink(Incoming::Closed(why));
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A reader handing out `chunks` one per read, then the end.
    pub(crate) struct Chunks(pub Vec<Vec<u8>>);

    impl Read for Chunks {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let c = self.0.remove(0);
            out[..c.len()].copy_from_slice(&c);
            Ok(c.len())
        }
    }

    fn collect(chunks: Vec<Vec<u8>>) -> Vec<Incoming> {
        let got = Mutex::new(Vec::new());
        read_loop(Chunks(chunks), |m| got.lock().unwrap().push(m));
        got.into_inner().unwrap()
    }

    /// A tiny PNG (`w` x `h`, RGB), base64.
    pub(crate) fn png_b64(w: u32, h: u32) -> String {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgb);
            let mut wr = enc.write_header().unwrap();
            wr.write_image_data(&vec![200; (w * h * 3) as usize]).unwrap();
        }
        base64::engine::general_purpose::STANDARD.encode(out)
    }

    #[test]
    fn messages_split_on_nul_however_reads_cut_them() {
        // Two messages in one read, then one across two reads.
        let got = collect(vec![
            b"{\"id\":1,\"result\":{}}\0{\"method\":\"A.b\",\"params\":{}}\0{\"id\":2,".to_vec(),
            b"\"result\":{\"x\":1}}\0".to_vec(),
        ]);
        assert_eq!(got.len(), 4, "{got:?}");
        assert_eq!(got[0], Incoming::Reply { id: 1, result: Ok(json!({})) });
        assert!(matches!(&got[1], Incoming::Event { method, session: None, .. } if method == "A.b"));
        assert_eq!(got[2], Incoming::Reply { id: 2, result: Ok(json!({"x": 1})) });
        assert!(matches!(got[3], Incoming::Closed(_)));
    }

    #[test]
    fn replies_carry_their_ids_and_errors() {
        let got = collect(vec![
            b"{\"id\":7,\"error\":{\"code\":-32000,\"message\":\"No target\"}}\0{\"id\":3,\"result\":{\"a\":true}}\0"
                .to_vec(),
        ]);
        assert_eq!(got[0], Incoming::Reply { id: 7, result: Err("No target".into()) });
        assert_eq!(got[1], Incoming::Reply { id: 3, result: Ok(json!({"a": true})) });
    }

    #[test]
    fn commands_are_numbered_and_carry_their_session() {
        let conn = Conn::new(Vec::new());
        assert_eq!(conn.send(None, "Target.createTarget", json!({"url": "about:blank"})).unwrap(), 1);
        assert_eq!(conn.send(Some("S1"), "Page.enable", json!({})).unwrap(), 2);
        let bytes = conn.writer.into_inner().unwrap();
        let msgs: Vec<Value> =
            bytes.split(|&b| b == 0).filter(|m| !m.is_empty()).map(|m| serde_json::from_slice(m).unwrap()).collect();
        assert_eq!(msgs[0], json!({"id": 1, "method": "Target.createTarget", "params": {"url": "about:blank"}}));
        assert_eq!(msgs[1], json!({"id": 2, "method": "Page.enable", "params": {}, "sessionId": "S1"}));
        assert_eq!(*bytes.last().unwrap(), 0, "each ends with NUL");
    }

    #[test]
    fn screencast_frames_are_decoded_with_their_ack() {
        let meta = json!({"pageScaleFactor": 2, "scrollOffsetX": 100.5, "scrollOffsetY": 75, "deviceWidth": 3});
        let msg = json!({"method": "Page.screencastFrame", "sessionId": "S1",
            "params": {"data": png_b64(3, 2), "sessionId": 42, "metadata": meta}});
        let mut bytes = serde_json::to_vec(&msg).unwrap();
        bytes.push(0);
        let got = collect(vec![bytes]);
        let Incoming::Frame { session, ack, frame, view } = &got[0] else { panic!("{got:?}") };
        assert_eq!((session.as_deref(), *ack), (Some("S1"), 42));
        assert_eq!(*view, View { scale: 2.0, x: 100.5, y: 75.0 }, "what the frame shows");
        assert_eq!(View::of_frame(&json!({})), View::default(), "no metadata: unmagnified at the top");
        let f = frame.as_ref().unwrap();
        assert_eq!((f.width, f.height, f.rgba.len()), (3, 2, 3 * 2 * 4));
        assert_eq!(&f.rgba[..4], &[200, 200, 200, 255]);
    }

    #[test]
    fn a_broken_frame_says_why() {
        assert!(decode_frame("not base64!").unwrap_err().starts_with("base64"));
        assert!(decode_frame("aGVsbG8=").unwrap_err().starts_with("png"));
    }

    #[test]
    fn the_end_of_the_stream_is_told() {
        let got = collect(vec![b"{\"id\":1,".to_vec()]);
        assert_eq!(got.len(), 1, "a message cut off is dropped");
        assert!(matches!(&got[0], Incoming::Closed(why) if why.contains("closed")));
    }
}
