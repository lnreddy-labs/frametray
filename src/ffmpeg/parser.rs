/// Incrementally splits a raw FFmpeg `image2pipe` (`-c:v mjpeg`) byte stream
/// into individual JPEG frames using SOI (`0xFF 0xD8`) and EOI (`0xFF 0xD9`) markers.
///
/// Uses a persistent `scan_pos` cursor and `head` read offset so large multi-chunk
/// frames are scanned in strictly O(N) total time without per-chunk rescanning or
/// per-frame buffer shifts.
#[derive(Default)]
pub struct JpegPipeSplitter {
    buf: Vec<u8>,
    /// Start index of active unconsumed bytes in `buf`.
    head: usize,
    /// True once SOI (`0xFF 0xD8`) has been located at `self.head`.
    in_frame: bool,
    /// Next index in `buf` from which to resume scanning for the current marker.
    scan_pos: usize,
}

/// Compact the internal buffer once the consumed prefix exceeds this threshold
/// and represents at least half of the buffer, bounding unused prefix memory.
const COMPACT_PREFIX_THRESHOLD: usize = 64 * 1024;

impl JpegPipeSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push newly read bytes and return all complete JPEG frames found so far.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        if !chunk.is_empty() {
            self.buf.extend_from_slice(chunk);
        }
        let mut frames = Vec::new();

        loop {
            if !self.in_frame {
                if self.head >= self.buf.len() {
                    self.buf.clear();
                    self.head = 0;
                    self.scan_pos = 0;
                    break;
                }

                let search_from = self.scan_pos.max(self.head);
                let Some(start) = find_marker(&self.buf, 0xD8, search_from) else {
                    // Keep at most 1 trailing 0xFF byte in case SOI splits across read boundaries.
                    let trailing_ff = self.buf.last().copied() == Some(0xFF);
                    self.buf.clear();
                    if trailing_ff {
                        self.buf.push(0xFF);
                    }
                    self.head = 0;
                    self.scan_pos = 0;
                    break;
                };

                self.head = start;
                self.in_frame = true;
                self.scan_pos = start + 2;
            }

            // Inside a frame: resume EOI scan from `self.scan_pos` (never rescanning prior chunks).
            let search_from = self.scan_pos.max(self.head + 2);
            let Some(end) = find_marker(&self.buf, 0xD9, search_from) else {
                // Only the final byte can pair with the first byte of the next chunk to form 0xFF 0xD9.
                self.scan_pos = self.buf.len().saturating_sub(1).max(self.head + 2);
                break;
            };

            let frame_end = end + 2;
            frames.push(self.buf[self.head..frame_end].to_vec());
            self.head = frame_end;
            self.in_frame = false;
            self.scan_pos = frame_end;
        }

        // O(1) reset when fully drained; otherwise compact only when the consumed prefix is large.
        if self.head >= self.buf.len() {
            self.buf.clear();
            self.head = 0;
            self.scan_pos = 0;
        } else if self.head >= COMPACT_PREFIX_THRESHOLD && self.head * 2 >= self.buf.len() {
            self.buf.drain(..self.head);
            self.scan_pos = self.scan_pos.saturating_sub(self.head);
            self.head = 0;
        }

        frames
    }
}

fn find_marker(haystack: &[u8], marker: u8, from: usize) -> Option<usize> {
    if haystack.len() < from + 2 {
        return None;
    }
    let limit = haystack.len() - 1;
    let mut i = from;
    while i < limit {
        let rel = haystack[i..limit].iter().position(|&b| b == 0xFF)?;
        let pos = i + rel;
        if haystack[pos + 1] == marker {
            return Some(pos);
        }
        i = pos + 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitter_handles_split_soi_and_eoi_markers() {
        let mut splitter = JpegPipeSplitter::new();
        let f1 = vec![0xFF, 0xD8, 0x10, 0x20, 0xFF, 0xD9];
        let f2 = vec![0xFF, 0xD8, 0xFF, 0xFF, 0x00, 0xFF, 0xD9];
        let f3 = vec![0xFF, 0xD8, 0xFF, 0xD9]; // minimal 4-byte frame

        assert!(splitter.push(&[]).is_empty());
        assert!(splitter.push(&[0x00, 0xAA, 0xFF]).is_empty());
        assert!(splitter.push(&[0xD8, 0x10]).is_empty());
        assert!(splitter.push(&[0x20, 0xFF]).is_empty());
        let out = splitter.push(&[0xD9, 0x99, 0xFF, 0xFF]);
        assert_eq!(out, vec![f1]);

        // SOI split after repeated 0xFF, EOI preceded by repeated 0xFF
        assert!(splitter.push(&[0xD8, 0xFF]).is_empty());
        assert!(splitter.push(&[0xFF, 0x00, 0xFF]).is_empty());
        let out = splitter.push(&[0xD9, 0xFF, 0xD8, 0xFF, 0xD9]);
        assert_eq!(out, vec![f2, f3]);
        assert!(splitter.buf.is_empty());
        assert_eq!(splitter.head, 0);
        assert_eq!(splitter.scan_pos, 0);
    }

    #[test]
    fn splitter_handles_large_multi_chunk_frames_linearly() {
        let mut splitter = JpegPipeSplitter::new();
        let payload_len = 512 * 1024; // 512 KB frame
        let mut frame1 = Vec::with_capacity(payload_len + 4);
        frame1.extend_from_slice(&[0xFF, 0xD8]);
        // Include plenty of non-EOI 0xFF bytes (e.g. 0xFF 0x00 stuffing) without accidental 0xD8/0xD9.
        for i in 0..payload_len {
            let b = if i % 64 == 0 {
                0xFF
            } else if i % 64 == 1 {
                0x00
            } else {
                (i % 200) as u8
            };
            frame1.push(b);
        }
        // Make sure last payload byte isn't 0xFF right before 0xFF 0xD9 accidentally shifting EOI
        if *frame1.last().unwrap() == 0xFF {
            *frame1.last_mut().unwrap() = 0x01;
        }
        frame1.extend_from_slice(&[0xFF, 0xD9]);

        let mut frame2 = vec![0xFF, 0xD8];
        frame2.resize(128 * 1024, 0x42);
        frame2.extend_from_slice(&[0xFF, 0xD9]);

        let mut stream = Vec::new();
        stream.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // leading garbage
        stream.extend_from_slice(&frame1);
        stream.extend_from_slice(&frame2);

        // Feed in 1024-byte chunks (512+ chunks for frame1 alone)
        let mut extracted = Vec::new();
        for chunk in stream.chunks(1024) {
            extracted.extend(splitter.push(chunk));
        }

        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[0], frame1);
        assert_eq!(extracted[1], frame2);
        assert!(splitter.buf.is_empty());
    }

    #[test]
    fn splitter_compacts_consumed_prefix_when_trailing_frame_incomplete() {
        let mut splitter = JpegPipeSplitter::new();
        let mut big = vec![0xFF, 0xD8];
        big.resize(100 * 1024, 0x11);
        big.extend_from_slice(&[0xFF, 0xD9]);

        // Complete 100 KB frame followed by start of a second incomplete frame in the same chunk.
        let mut combined = big.clone();
        combined.extend_from_slice(&[0xFF, 0xD8, 0xAA, 0xBB]);

        let out = splitter.push(&combined);
        assert_eq!(out, vec![big]);
        // Prefix >= 64 KB and >= half of buffer must have been compacted to head == 0.
        assert_eq!(splitter.head, 0);
        assert!(splitter.in_frame);
        assert_eq!(splitter.buf, vec![0xFF, 0xD8, 0xAA, 0xBB]);

        let out2 = splitter.push(&[0xCC, 0xFF, 0xD9]);
        assert_eq!(out2, vec![vec![0xFF, 0xD8, 0xAA, 0xBB, 0xCC, 0xFF, 0xD9]]);
        assert!(splitter.buf.is_empty());
    }
}
