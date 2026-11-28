//! Pure inherited-pipe framing; no IO, identity, clock or action grant.
#[cfg(test)]
mod tests;

pub(super) const VERSION: &str = "authelia-native-private-pipe/v1";
pub(super) const MAX_HEADER: usize = 16 * 1024;
pub(super) const MAX_BODY: usize = 64 * 1024;
const MAX_FRAME: usize = 4 + MAX_HEADER + MAX_BODY;

// Deliberately no Debug/Serialize for a header/frame carrying private context or
// payload. This internal typed snapshot is not a JSON authority constructor.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Header {
    pub(super) version: String,
    pub(super) original_context_digest: String,
    pub(super) attachment_binding_digest: String,
    pub(super) original_deadline_ref: String,
    pub(super) peer_nonce: String,
    pub(super) direction: String,
    pub(super) sequence: u64,
    pub(super) reply_to: u64,
    pub(super) operation: String,
    pub(super) payload_length: u64,
}

pub(super) struct Frame {
    pub(super) header: Header,
    pub(super) payload: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Held;
impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PRIVATE_PIPE_FRAME_HELD")
    }
}
impl std::fmt::Debug for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl std::error::Error for Held {}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl Header {
    fn validate(&self) -> Result<(), Held> {
        if self.version != VERSION
            || !digest(&self.original_context_digest)
            || !digest(&self.attachment_binding_digest)
            || !digest(&self.peer_nonce)
            || self.original_deadline_ref.is_empty()
            || self.original_deadline_ref.len() > 2048
            || self.original_deadline_ref.encode_utf16().count() > 512
            || self
                .original_deadline_ref
                .chars()
                .any(|c| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
            || !matches!(self.direction.as_str(), "host-to-native" | "native-to-host")
            || !matches!(
                self.operation.as_str(),
                "OPEN_ORIGINAL"
                    | "VALIDATE"
                    | "PASSWORD_USE"
                    | "FACTOR_ADMIT"
                    | "FACTOR_CURRENT"
                    | "CLOCK_READ"
                    | "FACTOR_USE"
                    | "TERMINAL_READ"
                    | "RECONCILE_READ"
                    | "CLOCK_SAMPLE_REQUEST"
                    | "CLOCK_SAMPLE_RESPONSE"
            )
            || (self.operation == "CLOCK_SAMPLE_REQUEST" && self.direction != "native-to-host")
            || (self.operation == "CLOCK_SAMPLE_RESPONSE" && self.direction != "host-to-native")
            || self.payload_length > MAX_BODY as u64
            || (self.operation == "OPEN_ORIGINAL"
                && self.direction == "host-to-native"
                && self.payload_length != 0)
        {
            return Err(Held);
        }
        Ok(())
    }
}

fn put_text(out: &mut Vec<u8>, text: &str) -> Result<(), Held> {
    let length = u32::try_from(text.len()).map_err(|_| Held)?;
    if out
        .len()
        .checked_add(4)
        .and_then(|n| n.checked_add(text.len()))
        .is_none_or(|n| n > MAX_HEADER)
    {
        return Err(Held);
    }
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(())
}
fn put_integer(out: &mut Vec<u8>, value: u64) -> Result<(), Held> {
    if out.len().checked_add(8).is_none_or(|n| n > MAX_HEADER) {
        return Err(Held);
    }
    out.extend_from_slice(&value.to_be_bytes());
    Ok(())
}

/// Copy one complete frame in the fixed selected order. No transport or grant.
pub(super) fn encode(header: &Header, payload: &[u8]) -> Result<Vec<u8>, Held> {
    header.validate()?;
    if payload.len() > MAX_BODY || header.payload_length != payload.len() as u64 {
        return Err(Held);
    }
    let mut bytes = Vec::new();
    for text in [
        &header.version,
        &header.original_context_digest,
        &header.attachment_binding_digest,
        &header.original_deadline_ref,
        &header.peer_nonce,
        &header.direction,
    ] {
        put_text(&mut bytes, text)?;
    }
    put_integer(&mut bytes, header.sequence)?;
    put_integer(&mut bytes, header.reply_to)?;
    put_text(&mut bytes, &header.operation)?;
    put_integer(&mut bytes, header.payload_length)?;
    let mut out = Vec::with_capacity(4 + bytes.len() + payload.len());
    out.extend_from_slice(&(u32::try_from(bytes.len()).map_err(|_| Held)?).to_be_bytes());
    out.extend_from_slice(&bytes);
    out.extend_from_slice(payload);
    Ok(out)
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}
impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], Held> {
        let end = self.offset.checked_add(length).ok_or(Held)?;
        let bytes = self.bytes.get(self.offset..end).ok_or(Held)?;
        self.offset = end;
        Ok(bytes)
    }
    fn integer(&mut self) -> Result<u64, Held> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().map_err(|_| Held)?,
        ))
    }
    fn text(&mut self) -> Result<String, Held> {
        let length = u32::from_be_bytes(self.take(4)?.try_into().map_err(|_| Held)?);
        let bytes = self.take(usize::try_from(length).map_err(|_| Held)?)?;
        Ok(std::str::from_utf8(bytes).map_err(|_| Held)?.to_owned())
    }
}

/// Expected is the trusted outstanding owner's snapshot, never wire authority.
/// This function is stateless: a repeated parse does not admit a replay.
pub(super) fn decode(frame: &[u8], expected: &Header) -> Result<Frame, Held> {
    expected.validate()?;
    if frame.len() < 4 || frame.len() > MAX_FRAME {
        return Err(Held);
    }
    let length = u32::from_be_bytes(frame[..4].try_into().map_err(|_| Held)?);
    let length = usize::try_from(length).map_err(|_| Held)?;
    if length > MAX_HEADER {
        return Err(Held);
    }
    let end = 4usize.checked_add(length).ok_or(Held)?;
    let bytes = frame.get(4..end).ok_or(Held)?;
    let mut reader = Reader { bytes, offset: 0 };
    let header = Header {
        version: reader.text()?,
        original_context_digest: reader.text()?,
        attachment_binding_digest: reader.text()?,
        original_deadline_ref: reader.text()?,
        peer_nonce: reader.text()?,
        direction: reader.text()?,
        sequence: reader.integer()?,
        reply_to: reader.integer()?,
        operation: reader.text()?,
        payload_length: reader.integer()?,
    };
    if reader.offset != bytes.len() {
        return Err(Held);
    }
    header.validate()?;
    let payload = frame.get(end..).ok_or(Held)?;
    if header.payload_length != payload.len() as u64 || &header != expected {
        return Err(Held);
    }
    Ok(Frame {
        header,
        payload: payload.to_vec(),
    })
}
