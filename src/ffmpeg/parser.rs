/// Incrementally splits a raw FFmpeg `image2pipe` (`-vcodec mjpeg`) byte stream
/// into individual JPEG frames using SOI (`0xFF 0xD8`) and EOI (`0xFF 0xD9`) markers.
#[derive(Default)]
pub struct JpegPipeSplitter {
    buf: Vec<u8>,
}

impl JpegPipeSplitter {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Push newly read bytes and return all complete JPEG frames found so far.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();

        loop {
            let Some(start) = find_marker(&self.buf, 0xD8, 0) else {
                // Keep at most 1 byte in case 0xFF splits across read boundaries.
                if self.buf.len() > 1 {
                    let tail = self.buf[self.buf.len() - 1];
                    self.buf.clear();
                    self.buf.push(tail);
                }
                break;
            };

            if start > 0 {
                self.buf.drain(..start);
            }

            let Some(end) = find_marker(&self.buf, 0xD9, 2) else {
                break;
            };

            let frame_end = end + 2;
            let frame = self.buf.drain(..frame_end).collect::<Vec<u8>>();
            frames.push(frame);
        }

        frames
    }
}

fn find_marker(haystack: &[u8], marker: u8, from: usize) -> Option<usize> {
    if haystack.len() < from + 2 {
        return None;
    }
    let mut i = from;
    while i + 1 < haystack.len() {
        if haystack[i] == 0xFF && haystack[i + 1] == marker {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Metadata extracted from a single FFmpeg `showinfo` log line.
#[derive(Debug, Clone, PartialEq)]
pub struct ShowInfoFrame {
    pub index: usize,
    pub pts_time: f64,
}

/// Parse FFmpeg `showinfo` stderr lines into `(frame_index, pts_time)` entries.
/// Example line:
/// `[Parsed_showinfo_2 @ 0x...] n:   3 pts:  45000 pts_time:3.0     duration:...`
pub fn parse_showinfo_line(line: &str) -> Option<ShowInfoFrame> {
    if !line.contains("Parsed_showinfo") || !line.contains("pts_time:") {
        return None;
    }
    let index = parse_field_after(line, "n:")?.parse::<usize>().ok()?;
    let pts_time = parse_field_after(line, "pts_time:")?.parse::<f64>().ok()?;
    Some(ShowInfoFrame { index, pts_time })
}

fn parse_field_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let pos = line.find(key)?;
    let rest = line[pos + key.len()..].trim_start();
    let end = rest
        .find(|c: char| c.is_whitespace())
        .unwrap_or(rest.len());
    let token = &rest[..end];
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// Parse a `Duration: HH:MM:SS.xx` line from FFmpeg/ffprobe output into seconds.
pub fn parse_duration_line(output: &str) -> Option<f64> {
    for line in output.lines() {
        if let Some(pos) = line.find("Duration:") {
            let rest = line[pos + "Duration:".len()..].trim_start();
            let token = rest.split(',').next()?.trim();
            let parts: Vec<&str> = token.split(':').collect();
            if parts.len() == 3 {
                let h = parts[0].parse::<f64>().ok()?;
                let m = parts[1].parse::<f64>().ok()?;
                let s = parts[2].parse::<f64>().ok()?;
                return Some(h * 3600.0 + m * 60.0 + s);
            }
        }
    }
    None
}
