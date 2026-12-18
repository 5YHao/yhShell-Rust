//! Transport-independent ZMODEM codec, sender and receiver (lrzsz compatible).
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
pub const ZCRCE: u8 = 0x68;
pub const ZCRCG: u8 = 0x69;
pub const ZCRCQ: u8 = 0x6a;
pub const ZCRCW: u8 = 0x6b;
pub const ABORT: &[u8] =
    b"\x18\x18\x18\x18\x18\x18\x18\x18\x08\x08\x08\x08\x08\x08\x08\x08\x08\x08";
pub type Result<T> = std::result::Result<T, String>;
pub fn crc16(data: &[u8]) -> u16 {
    let mut c = 0u16;
    for b in data.iter().copied().chain([0, 0]) {
        let mut t = c & 0xff00;
        for _ in 0..8 {
            t = if t & 0x8000 != 0 {
                (t << 1) ^ 0x1021
            } else {
                t << 1
            };
        }
        c = t ^ (c << 8) ^ b as u16;
    }
    c
}
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for b in data {
        c ^= *b as u32;
        for _ in 0..8 {
            c = (c >> 1) ^ if c & 1 != 0 { 0xedb88320 } else { 0 };
        }
    }
    !c
}
pub fn escape(data: &[u8], ctrl: bool, mut last: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for &b in data {
        if matches!(b, 0x18 | 0x11 | 0x13 | 0x91 | 0x93)
            || (ctrl && b & 0x60 == 0)
            || (matches!(b, 13 | 0x8d) && (ctrl || last & 0x7f == 0x40))
        {
            out.extend([0x18, b ^ 0x40]);
        } else {
            out.push(b);
        }
        last = b;
    }
    out
}
#[derive(Clone, Debug)]
pub struct Header {
    pub frame: u8,
    pub data: [u8; 4],
}
impl Header {
    pub fn offset(&self) -> u32 {
        u32::from_le_bytes(self.data)
    }
}
#[derive(Default)]
struct Pipe {
    bytes: VecDeque<u8>,
    eof: bool,
    cancelled: bool,
}
#[derive(Clone)]
pub struct Link {
    inner: Arc<(Mutex<Pipe>, Condvar)>,
    writer: Arc<dyn Fn(Vec<u8>) -> Result<()> + Send + Sync>,
}
impl Link {
    pub fn new(writer: impl Fn(Vec<u8>) -> Result<()> + Send + Sync + 'static) -> Self {
        Self {
            inner: Arc::new((Mutex::new(Pipe::default()), Condvar::new())),
            writer: Arc::new(writer),
        }
    }
    pub fn feed(&self, b: &[u8]) {
        let (m, c) = &*self.inner;
        m.lock().unwrap().bytes.extend(b);
        c.notify_all();
    }
    pub fn eof(&self) {
        let (m, c) = &*self.inner;
        m.lock().unwrap().eof = true;
        c.notify_all();
    }
    pub fn cancel(&self) {
        let (m, c) = &*self.inner;
        m.lock().unwrap().cancelled = true;
        c.notify_all();
    }
    pub fn abort(&self) {
        if !self.inner.0.lock().unwrap().eof {
            let _ = (self.writer)(ABORT.to_vec());
        }
    }
    pub fn write(&self, b: Vec<u8>) -> Result<()> {
        if self.inner.0.lock().unwrap().cancelled {
            return Err("已取消传输".into());
        }
        (self.writer)(b)
    }
    pub fn byte(&self, deadline: Instant) -> Result<u8> {
        let (m, c) = &*self.inner;
        let mut p = m.lock().unwrap();
        loop {
            if p.cancelled {
                return Err("已取消传输".into());
            }
            if let Some(b) = p.bytes.pop_front() {
                return Ok(b);
            }
            if p.eof {
                return Err("SSH 连接已关闭".into());
            }
            let d = deadline.saturating_duration_since(Instant::now());
            if d.is_zero() {
                return Err("等待远端响应超时".into());
            }
            p = c.wait_timeout(p, d).unwrap().0;
        }
    }
    pub fn leftover(&self) -> Vec<u8> {
        self.inner.0.lock().unwrap().bytes.drain(..).collect()
    }
    fn strip_tail(&self) {
        let (m, c) = &*self.inner;
        let mut p = m.lock().unwrap();
        for _ in 0..3 {
            if p.bytes.is_empty() && !p.eof && !p.cancelled {
                p = c.wait_timeout(p, Duration::from_millis(150)).unwrap().0;
            }
            match p.bytes.front() {
                Some(13 | 10 | 0x8d | 0x8a | 0x11) => {
                    p.bytes.pop_front();
                }
                _ => break,
            }
        }
    }
}
pub struct Codec {
    pub link: Link,
    pub tx32: bool,
    pub rx32: bool,
    last: u8,
}
impl Codec {
    pub fn new(link: Link) -> Self {
        Self {
            link,
            tx32: false,
            rx32: false,
            last: 0,
        }
    }
    fn enc(&mut self, b: &[u8]) -> Vec<u8> {
        let out = escape(b, true, self.last);
        if let Some(v) = b.last() {
            self.last = *v;
        }
        out
    }
    pub fn hex(&mut self, f: u8, d: [u8; 4]) -> Result<()> {
        let mut body = vec![f];
        body.extend(d);
        body.extend(crc16(&body).to_be_bytes());
        let mut out = b"**\x18B".to_vec();
        for b in body {
            out.extend(format!("{b:02x}").bytes());
        }
        out.extend(b"\r\n");
        if f != 3 && f != 8 {
            out.push(0x11);
        }
        self.link.write(out)
    }
    pub fn bin(&mut self, f: u8, d: [u8; 4]) -> Result<()> {
        let mut body = vec![f];
        body.extend(d);
        if self.tx32 {
            body.extend(crc32(&body).to_le_bytes());
        } else {
            body.extend(crc16(&body).to_be_bytes());
        }
        let mut out = vec![42, 24, if self.tx32 { 67 } else { 65 }];
        out.extend(self.enc(&body));
        self.link.write(out)
    }
    pub fn packet(&mut self, p: &[u8], end: u8) -> Result<()> {
        let mut body = p.to_vec();
        body.push(end);
        let crc = if self.tx32 {
            crc32(&body).to_le_bytes().to_vec()
        } else {
            crc16(&body).to_be_bytes().to_vec()
        };
        let mut out = self.enc(p);
        out.extend([24, end]);
        out.extend(self.enc(&crc));
        self.link.write(out)
    }
    fn plain(&self, d: Instant) -> Result<u8> {
        loop {
            let b = self.link.byte(d)?;
            if !matches!(b, 0x11 | 0x13 | 0x91 | 0x93) {
                return Ok(b);
            }
        }
    }
    fn decoded(&self, d: Instant) -> Result<u8> {
        let b = self.plain(d)?;
        if b != 24 {
            return Ok(b);
        }
        let n = self.plain(d)?;
        match n {
            0x6c => Ok(127),
            0x6d => Ok(255),
            _ if n & 0x60 == 0x40 => Ok(n ^ 0x40),
            _ => Err("非法 ZDLE 转义".into()),
        }
    }
    pub fn header(&mut self, seconds: u64) -> Result<Header> {
        let d = Instant::now() + Duration::from_secs(seconds);
        let mut garbage = 0;
        let mut bad = 0;
        loop {
            let b = self.plain(d)?;
            if b == 24 {
                let mut n = 1;
                while n < 5 {
                    if self.plain(d)? != 24 {
                        break;
                    }
                    n += 1;
                }
                if n == 5 {
                    return Err("对端取消了传输".into());
                }
                continue;
            }
            if b != 42 {
                garbage += 1;
                if garbage > 65536 {
                    return Err("没有找到 ZMODEM 帧头".into());
                }
                continue;
            }
            let mut b = self.plain(d)?;
            while b == 42 {
                b = self.plain(d)?;
            }
            if b != 24 {
                continue;
            }
            let kind = self.plain(d)?;
            if !matches!(kind, 65 | 66 | 67) {
                continue;
            }
            let len = if kind == 67 { 9 } else { 7 };
            let mut raw = Vec::new();
            for _ in 0..len {
                let b = if kind == 66 {
                    let a = self.plain(d)?;
                    let b = self.plain(d)?;
                    let s = [a, b];
                    u8::from_str_radix(std::str::from_utf8(&s).map_err(|_| "非法十六进制")?, 16)
                        .map_err(|_| "非法十六进制")?
                } else {
                    self.decoded(d)?
                };
                raw.push(b);
            }
            let valid = if kind == 67 {
                crc32(&raw[..5]) == u32::from_le_bytes(raw[5..9].try_into().unwrap())
            } else {
                crc16(&raw[..5]) == u16::from_be_bytes(raw[5..7].try_into().unwrap())
            };
            if !valid {
                bad += 1;
                if bad > 8 {
                    return Err("帧头 CRC 校验失败".into());
                }
                continue;
            }
            self.rx32 = kind == 67;
            if kind == 66 {
                self.link.strip_tail();
            }
            return Ok(Header {
                frame: raw[0],
                data: raw[1..5].try_into().unwrap(),
            });
        }
    }
    pub fn subpacket(&mut self) -> Result<(Vec<u8>, u8)> {
        let d = Instant::now() + Duration::from_secs(60);
        let mut p = Vec::new();
        let end;
        loop {
            let b = self.plain(d)?;
            if b != 24 {
                p.push(b);
            } else {
                let n = self.plain(d)?;
                if matches!(n, ZCRCE | ZCRCG | ZCRCQ | ZCRCW) {
                    end = n;
                    break;
                }
                match n {
                    24 => return Err("对端取消了传输".into()),
                    0x6c => p.push(127),
                    0x6d => p.push(255),
                    _ if n & 0x60 == 0x40 => p.push(n ^ 0x40),
                    _ => return Err("非法数据转义".into()),
                }
            }
            if p.len() > 1 << 20 {
                return Err("数据子包过大".into());
            }
        }
        let mut c = Vec::new();
        for _ in 0..if self.rx32 { 4 } else { 2 } {
            c.push(self.decoded(d)?);
        }
        let mut body = p.clone();
        body.push(end);
        let valid = if self.rx32 {
            crc32(&body) == u32::from_le_bytes(c.try_into().unwrap())
        } else {
            crc16(&body) == u16::from_be_bytes(c.try_into().unwrap())
        };
        if !valid {
            return Err("数据子包 CRC 校验失败".into());
        }
        Ok((p, end))
    }
    pub fn wait(&mut self, wanted: &[u8], seconds: u64) -> Result<Header> {
        let d = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < d {
            let h = self.header(d.saturating_duration_since(Instant::now()).as_secs().max(1))?;
            if matches!(h.frame, 7 | 16) {
                return Err("对端取消了传输".into());
            }
            if wanted.contains(&h.frame) {
                return Ok(h);
            }
        }
        Err("等待远端响应超时".into())
    }
}
pub fn safe_filename(name: &str) -> String {
    let n = name.rsplit(['\\', '/']).next().unwrap_or("");
    let n: String = n
        .chars()
        .map(|c| {
            if c < ' ' || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut n = n
        .trim_matches([' ', '.'])
        .chars()
        .take(180)
        .collect::<String>();
    if n.is_empty() {
        n = "download".into();
    }
    let stem = n.split('.').next().unwrap().to_uppercase();
    if ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
    {
        n.insert(0, '_');
    }
    n
}
pub enum Progress {
    File(String, u64),
    Bytes(u64, u64),
    Done(String, u64, String),
}
pub fn receive(
    c: &mut Codec,
    dir: &Path,
    overwrite: bool,
    mut progress: impl FnMut(Progress),
) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut file: Option<File> = None;
    let mut current = (String::new(), 0u64, PathBuf::new(), 0u64);
    c.hex(1, [0, 0, 0, 0x63])?;
    loop {
        let h = c.header(60)?;
        match h.frame {
            0 | 1 | 5 | 6 | 15 => {}
            2 => {
                let _ = c.subpacket();
                c.hex(3, [0; 4])?;
            }
            4 => {
                if file.is_some() {
                    return Err("上一文件尚未结束".into());
                }
                let (p, _) = c.subpacket()?;
                let mut parts = p.splitn(2, |b| *b == 0);
                let name = safe_filename(&String::from_utf8_lossy(parts.next().unwrap_or(&[])));
                let meta = String::from_utf8_lossy(parts.next().unwrap_or(&[]));
                let size = meta
                    .split_whitespace()
                    .next()
                    .unwrap_or("0")
                    .parse::<u64>()
                    .unwrap_or(0);
                let mut path = dir.join(&name);
                let mut index = 0;
                let f = loop {
                    let mut opts = OpenOptions::new();
                    opts.write(true);
                    if overwrite {
                        opts.create(true).truncate(true);
                    } else {
                        opts.create_new(true);
                    }
                    match opts.open(&path) {
                        Ok(f) => break f,
                        Err(e) if !overwrite && e.kind() == std::io::ErrorKind::AlreadyExists => {
                            index += 1;
                            if index > 10000 {
                                return Err("同名文件过多".into());
                            }
                            let p = Path::new(&name);
                            path = dir.join(format!(
                                "{} ({}){}",
                                p.file_stem().unwrap_or_default().to_string_lossy(),
                                index,
                                p.extension()
                                    .map(|s| format!(".{}", s.to_string_lossy()))
                                    .unwrap_or_default()
                            ));
                        }
                        Err(e) => return Err(e.to_string()),
                    }
                };
                let name = path.file_name().unwrap().to_string_lossy().to_string();
                progress(Progress::File(name.clone(), size));
                current = (name, size, path, 0);
                file = Some(f);
                c.hex(9, [0; 4])?;
            }
            10 => {
                let f = file.as_mut().ok_or("未收到文件名就开始传输数据")?;
                if h.offset() as u64 != current.3 {
                    c.hex(9, (current.3 as u32).to_le_bytes())?;
                    continue;
                }
                loop {
                    let (p, end) = match c.subpacket() {
                        Ok(v) => v,
                        Err(e) if e.contains("CRC") => {
                            c.hex(9, (current.3 as u32).to_le_bytes())?;
                            break;
                        }
                        Err(e) => return Err(e),
                    };
                    f.write_all(&p).map_err(|e| e.to_string())?;
                    current.3 += p.len() as u64;
                    if current.3 > u32::MAX as u64 {
                        return Err("ZMODEM 文件超过 4 GiB".into());
                    }
                    progress(Progress::Bytes(current.3, current.1));
                    if matches!(end, ZCRCQ | ZCRCW) {
                        c.hex(3, (current.3 as u32).to_le_bytes())?;
                    }
                    if matches!(end, ZCRCE | ZCRCW) {
                        break;
                    }
                }
            }
            11 => {
                if h.offset() as u64 != current.3 {
                    c.hex(9, (current.3 as u32).to_le_bytes())?;
                    continue;
                }
                if let Some(mut f) = file.take() {
                    f.flush().map_err(|e| e.to_string())?;
                    progress(Progress::Done(
                        current.0.clone(),
                        current.3,
                        current.2.to_string_lossy().into(),
                    ));
                }
                c.hex(1, [0, 0, 0, 0x63])?;
            }
            8 => {
                c.hex(8, [0; 4])?;
                c.link.write(b"OO".to_vec())?;
                return Ok(());
            }
            7 | 12 | 16 => return Err("远端中止了传输".into()),
            _ => return Err(format!("接收时收到意外帧 {}", h.frame)),
        }
    }
}
fn stream(
    c: &mut Codec,
    path: &Path,
    size: u64,
    offset: u64,
    progress: &mut impl FnMut(Progress),
) -> Result<()> {
    if offset > size {
        return Err("无效的续传位置".into());
    }
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    c.bin(10, (offset as u32).to_le_bytes())?;
    let mut done = offset;
    let mut buf = [0; 8192];
    while done < size {
        let n = f
            .read(&mut buf[..(size - done).min(8192) as usize])
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("本地文件在传输时被截断".into());
        }
        done += n as u64;
        c.packet(&buf[..n], if done == size { ZCRCE } else { ZCRCG })?;
        progress(Progress::Bytes(done, size));
    }
    if done == offset {
        c.packet(&[], ZCRCE)?;
    }
    Ok(())
}
pub fn send(
    c: &mut Codec,
    first: Header,
    paths: &[PathBuf],
    mut progress: impl FnMut(Progress),
) -> Result<Vec<String>> {
    c.tx32 = first.data[3] & 0x20 != 0;
    let mut skipped = Vec::new();
    let mut remaining = paths
        .iter()
        .filter_map(|p| fs::metadata(p).ok())
        .map(|m| m.len())
        .sum::<u64>();
    'files: for (i, path) in paths.iter().enumerate() {
        let m = fs::metadata(path).map_err(|e| e.to_string())?;
        let size = m.len();
        if size > u32::MAX as u64 {
            return Err("ZMODEM 文件超过 4 GiB".into());
        }
        let name = path
            .file_name()
            .ok_or("无效文件路径")?
            .to_string_lossy()
            .to_string();
        progress(Progress::File(name.clone(), size));
        let mut payload = name.as_bytes().to_vec();
        payload.push(0);
        payload.extend(
            format!(
                "{} {:o} 100644 0 {} {}",
                size,
                m.modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|t| t.as_secs())
                    .unwrap_or(0),
                paths.len() - i,
                remaining
            )
            .bytes(),
        );
        payload.push(0);
        let mut accepted = None;
        for _ in 0..4 {
            c.bin(4, [0, 0, 0, 1])?;
            c.packet(&payload, ZCRCW)?;
            let h = c.wait(&[9, 5, 6, 8], 30)?;
            match h.frame {
                9 => {
                    accepted = Some(h.offset() as u64);
                    break;
                }
                5 => {
                    skipped.push(name);
                    remaining = remaining.saturating_sub(size);
                    continue 'files;
                }
                6 => {}
                _ => return Err(format!("远端在接收「{name}」前结束了传输")),
            }
        }
        stream(
            c,
            path,
            size,
            accepted.ok_or("远端一直拒绝文件头")?,
            &mut progress,
        )?;
        let mut finished = false;
        for _ in 0..6 {
            c.bin(11, (size as u32).to_le_bytes())?;
            let h = c.wait(&[1, 9, 8, 5], 30)?;
            match h.frame {
                1 => {
                    finished = true;
                    break;
                }
                9 => stream(c, path, size, h.offset() as u64, &mut progress)?,
                _ => return Err("远端提前结束传输".into()),
            }
        }
        if !finished {
            return Err("远端没有确认文件结束".into());
        }
        progress(Progress::Done(name, size, path.to_string_lossy().into()));
        remaining = remaining.saturating_sub(size);
    }
    c.hex(8, [0; 4])?;
    c.wait(&[8], 20)?;
    c.link.write(b"OO".to_vec())?;
    Ok(skipped)
}
/// Find handshake in a streaming buffer; caller retains the last 3 bytes.
pub fn detect(b: &[u8]) -> Option<usize> {
    (0..b.len()).find(|&i| {
        b[i..].starts_with(b"**\x18B00")
            || b[i..].starts_with(b"**\x18B01")
            || b[i..].starts_with(b"*\x18A\x00")
            || b[i..].starts_with(b"*\x18A\x01")
            || b[i..].starts_with(b"*\x18C\x00")
            || b[i..].starts_with(b"*\x18C\x01")
            || b[i..].starts_with(b"*\x18A\x18@")
            || b[i..].starts_with(b"*\x18A\x18A")
            || b[i..].starts_with(b"*\x18C\x18@")
            || b[i..].starts_with(b"*\x18C\x18A")
    })
}
#[cfg(test)]
mod tests {
    #[test]
    fn transfer_end_to_end() {
        let dir = std::env::temp_dir().join(format!("yhs-zmodem-{}", std::process::id()));
        fs::create_dir_all(dir.join("in")).unwrap();
        fs::create_dir_all(dir.join("out")).unwrap();
        let data = (0..100_000).map(|i| (i % 256) as u8).collect::<Vec<_>>();
        let source = dir.join("in").join("all-bytes.bin");
        fs::write(&source, &data).unwrap();
        let empty = dir.join("in").join("empty.txt");
        fs::write(&empty, b"").unwrap();
        for width in [false, true] {
            let target = dir.join("out").join(if width { "crc32" } else { "crc16" });
            let a_slot: Arc<Mutex<Option<Link>>> = Arc::new(Mutex::new(None));
            let b_slot = a_slot.clone();
            let a = Link::new(move |v| {
                b_slot.lock().unwrap().as_ref().unwrap().feed(&v);
                Ok(())
            });
            let a_clone = a.clone();
            let b = Link::new(move |v| {
                a_clone.feed(&v);
                Ok(())
            });
            *a_slot.lock().unwrap() = Some(b.clone());
            let out = target.clone();
            let receiver =
                std::thread::spawn(move || receive(&mut Codec::new(b), &out, false, |_| {}));
            let mut sender = Codec::new(a);
            let mut init = sender.header(2).unwrap();
            if !width {
                init.data[3] &= !0x20;
            }
            assert!(
                send(&mut sender, init, &[source.clone(), empty.clone()], |_| {})
                    .unwrap()
                    .is_empty()
            );
            receiver.join().unwrap().unwrap();
            assert_eq!(fs::read(target.join("all-bytes.bin")).unwrap(), data);
            assert_eq!(fs::read(target.join("empty.txt")).unwrap(), b"");
        } // Leave test artifacts in the OS temporary directory for failure diagnosis.
    }
    #[test]
    fn skipping_an_offer_still_finishes_the_batch() {
        let source = std::env::current_exe().unwrap();
        let name = source.file_name().unwrap().to_string_lossy().into_owned();
        let size = source.metadata().unwrap().len() as u32;
        let (writes, wire) = std::sync::mpsc::channel();
        let sender_link = Link::new(move |bytes| writes.send(bytes).map_err(|e| e.to_string()));
        let peer_link = Link::new({
            let sender_link = sender_link.clone();
            move |bytes| {
                sender_link.feed(&bytes);
                Ok(())
            }
        });
        let task = std::thread::spawn(move || {
            let first = Header {
                frame: 1,
                data: [0, 0, 0, 0x60],
            };
            send(&mut Codec::new(sender_link), first, &[source.clone(), source], |_| {})
        });
        let mut peer = Codec::new(peer_link.clone());
        let read = || wire.recv_timeout(Duration::from_secs(3)).unwrap();
        for response in [5, 9] {
            peer_link.feed(&read());
            assert_eq!(peer.header(1).unwrap().frame, 4);
            peer_link.feed(&read());
            let (offer, end) = peer.subpacket().unwrap();
            assert_eq!(end, ZCRCW);
            assert!(offer.starts_with(format!("{name}\0").as_bytes()));
            assert_eq!(offer.last(), Some(&0));
            let offset = if response == 9 { size.to_le_bytes() } else { [0; 4] };
            peer.hex(response, offset).unwrap();
        }
        peer_link.feed(&read());
        let data = peer.header(1).unwrap();
        assert_eq!((data.frame, data.offset()), (10, size));
        peer_link.feed(&read());
        assert_eq!(peer.subpacket().unwrap(), (vec![], ZCRCE));
        peer_link.feed(&read());
        assert_eq!(peer.header(1).unwrap().frame, 11);
        peer.hex(1, [0; 4]).unwrap();
        peer_link.feed(&read());
        assert_eq!(peer.header(1).unwrap().frame, 8);
        peer.hex(8, [0; 4]).unwrap();
        assert_eq!(read(), b"OO");
        assert_eq!(task.join().unwrap().unwrap(), [name]);
    }

    #[test]
    fn corrupt_packet_and_cancel() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out = bytes.clone();
        let link = Link::new(move |v| {
            out.lock().unwrap().extend(v);
            Ok(())
        });
        let mut c = Codec::new(link.clone());
        c.packet(b"abc", ZCRCE).unwrap();
        let mut wire = bytes.lock().unwrap().clone();
        wire[0] ^= 1;
        link.feed(&wire);
        assert!(c.subpacket().unwrap_err().contains("CRC"));
        link.cancel();
        assert!(link.byte(Instant::now() + Duration::from_secs(1)).is_err());
    }
    use super::*;
    #[test]
    fn vectors() {
        assert_eq!(crc16(b"123456789"), 0x31c3);
        assert_eq!(crc32(b"123456789"), 0xcbf43926);
        assert_eq!(safe_filename("../../CON.txt"), "_CON.txt");
        assert_eq!(safe_filename("..\\evil:foo. "), "evil_foo");
    }
    #[test]
    fn roundtrip() {
        for width in [false, true] {
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let b = bytes.clone();
            let link = Link::new(move |v| {
                b.lock().unwrap().extend(v);
                Ok(())
            });
            let mut c = Codec::new(link.clone());
            c.tx32 = width;
            c.bin(10, 123u32.to_le_bytes()).unwrap();
            c.packet(&(0..=255).collect::<Vec<_>>(), ZCRCW).unwrap();
            link.feed(&bytes.lock().unwrap());
            assert_eq!(c.header(1).unwrap().offset(), 123);
            assert_eq!(c.subpacket().unwrap(), ((0..=255).collect(), ZCRCW));
        }
    }
}
