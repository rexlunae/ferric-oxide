use std::cmp;

use rand::rngs::SmallRng;
use rand::SeedableRng;
use syscall::error::*;
use syscall::Error;

pub mod dgram;
mod scheme;
pub mod stream;
mod wire;

use self::wire::{
    CmsgHeader, Credentials, MsghdrHeader, SocketToken, SockoptValue, UsizeWord, CMSG_HEADER_BYTES,
    I32_WIRE_BYTES, MSGHDR_HEADER_BYTES, SOCKET_TOKEN_BYTES, USIZE_WIRE_BYTES,
};

// TODO: Remove this when Rust libc crate is updated to include SCM_CREDENTIALS
const SCM_CREDENTIALS: i32 = 2;

const MAX_DGRAM_MSG_LEN: usize = 65536;
const MIN_RECV_MSG_LEN: usize = USIZE_WIRE_BYTES * 2; // name_len, payload_len,

// The man7 pages say that the default is doubled and equal to 2048,
// but the Linux kernel defines it this way plus alignments.
const SOCK_MIN_SNDBUF: usize = 2048 * 2;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Credential {
    pid: i32,
    uid: i32,
    gid: i32,
}
impl Credential {
    fn new(pid: i32, uid: i32, gid: i32) -> Self {
        Self { pid, uid, gid }
    }

    /// Ferric Oxide: the credentials a message from process `pid` carries, as procmgr
    /// reports them through `cap_fd`. Like the kernel's caller IDs and Linux's
    /// `SCM_CREDENTIALS`, these are the effective IDs.
    fn of_process(cap_fd: usize, pid: usize) -> syscall::Result<Self> {
        let creds = scheme_utils::proc_credentials(cap_fd, pid)?;
        Ok(Self::new(
            creds.pid as i32,
            creds.euid as i32,
            creds.egid as i32,
        ))
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct AncillaryData {
    cred: Credential,
    num_fds: usize,
    name: Option<String>,
}
impl AncillaryData {
    fn new(cred: Credential, name: Option<String>) -> Self {
        Self {
            cred,
            name,
            ..Default::default()
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DataPacket {
    payload: Vec<u8>,
    ancillary_data: AncillaryData,
    // Only for stream packets
    read_offset: usize,
    ancillary_taken: bool,
}

impl DataPacket {
    fn new(payload: Vec<u8>, ancillary_data: AncillaryData) -> Self {
        Self {
            payload,
            ancillary_data,
            read_offset: 0,
            ancillary_taken: false,
        }
    }

    fn len(&self) -> usize {
        self.payload.len()
    }

    fn from_stream(stream: &[u8], name: Option<String>, cred: Credential) -> Result<Self> {
        let mut cursor: usize = 0;
        let payload_len = read_usize_word(&stream[cursor..])?;
        cursor += USIZE_WIRE_BYTES;
        let payload = stream
            .get(cursor..cursor + payload_len)
            .ok_or_else(|| {
                eprintln!("Message::from_stream: Stream too short for payload. Expected len {}, actual remaining len {}", payload_len, stream.len() - cursor);
                Error::new(EINVAL)
            })?;
        cursor += payload_len;

        // Create a new message with the payload and credentials
        let mut message = Self::new(payload.to_vec(), AncillaryData::new(cred, name));

        while let Some(cmsg_header) = CmsgHeader::read(&stream[cursor..]) {
            cursor += CMSG_HEADER_BYTES;
            let data_len = cmsg_header.data_len();
            let data_stream = stream
                .get(cursor..cursor + data_len)
                .ok_or_else(|| {
                    eprintln!("Message::from_stream: Stream too short for ancillary data. Expected len {}, actual remaining len {}", data_len, stream.len() - cursor);
                    Error::new(EINVAL)
                })?;

            match (cmsg_header.level(), cmsg_header.c_type()) {
                (libc::SOL_SOCKET, libc::SCM_RIGHTS) => {
                    // Handle file descriptor passing
                    let num_fds = read_usize_word(data_stream)?;
                    message.ancillary_data.num_fds += num_fds;
                }
                (libc::SOL_SOCKET, SCM_CREDENTIALS) => {}
                _ => {
                    eprintln!(
                        "Message::from_stream: Unsupported cmsg type received. level: {}, type: {}",
                        cmsg_header.level(),
                        cmsg_header.c_type()
                    );
                    return Err(Error::new(EOPNOTSUPP));
                }
            }
            cursor += data_len;
        }
        Ok(message)
    }
}

fn read_usize_word(buffer: &[u8]) -> Result<usize, Error> {
    UsizeWord::read(buffer)
        .map(UsizeWord::value)
        .ok_or_else(|| short_read_error(USIZE_WIRE_BYTES, buffer.len()))
}

fn read_i32_word(buffer: &[u8]) -> Result<i32, Error> {
    SockoptValue::read(buffer)
        .map(SockoptValue::value)
        .ok_or_else(|| short_read_error(I32_WIRE_BYTES, buffer.len()))
}

fn read_token_word(buffer: &[u8]) -> Result<u64, Error> {
    SocketToken::read(buffer)
        .map(SocketToken::value)
        .ok_or_else(|| short_read_error(SOCKET_TOKEN_BYTES, buffer.len()))
}

fn short_read_error(size: usize, len: usize) -> Error {
    eprintln!(
        "read_num: buffer is too short to read num of size {} (buffer len: {})",
        size, len
    );
    Error::new(EINVAL)
}

fn read_msghdr_info(stream: &mut [u8]) -> Result<(usize, usize, usize)> {
    if stream.len() < MSGHDR_HEADER_BYTES {
        eprintln!(
            "get_msghdr_info: stream buffer is too small to read headers. len: {}",
            stream.len()
        );
        return Err(Error::new(EINVAL));
    }
    let header = MsghdrHeader::read(stream)
        .ok_or_else(|| short_read_error(MSGHDR_HEADER_BYTES, stream.len()))?;
    // Clear the stream buffer
    stream[..MSGHDR_HEADER_BYTES].fill(0u8);
    Ok((header.name_len, header.iov_size, header.controllen))
}

struct MsgWriter<'a> {
    buffer: &'a mut [u8],
    written_len: usize,
}
impl<'a> MsgWriter<'a> {
    fn new(buffer: &'a mut [u8]) -> Self {
        Self {
            buffer,
            written_len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.written_len
    }

    fn write_name(
        &mut self,
        name: Option<String>,
        name_buf_size: usize,
        name_write_fn: impl FnOnce(&String, &mut [u8]) -> Result<usize>,
    ) -> Result<()> {
        if self.buffer.len() < self.written_len + USIZE_WIRE_BYTES {
            eprintln!("MsgWriter::write_name: Buffer too small to write name length. written_len: {}, buffer_len: {}", self.written_len, self.buffer.len());
            self.written_len = self.buffer.len();
            return Ok(());
        }
        if let Some(name) = name {
            let copy_len = cmp::min(
                name_buf_size,
                self.buffer.len() - self.written_len - USIZE_WIRE_BYTES,
            );
            if name_buf_size > 0 && copy_len < name.len() {
                eprintln!("MsgWriter::write_name: Name will be truncated. Full length: {}, buffer available: {}", name.len(), copy_len);
            }
            let name_len = name_write_fn(
                &name,
                &mut self.buffer[self.written_len + USIZE_WIRE_BYTES
                    ..self.written_len + USIZE_WIRE_BYTES + copy_len],
            )?;
            UsizeWord::new(name_len)
                .write(&mut self.buffer[self.written_len..self.written_len + USIZE_WIRE_BYTES]);
            self.written_len += USIZE_WIRE_BYTES + name_len;
            Ok(())
        } else {
            self.written_len += USIZE_WIRE_BYTES;
            Ok(())
        }
    }

    fn write_payload(&mut self, payload: &[u8], full_len: usize, iov_size: usize) -> Result<usize> {
        let Some(payload_len_buffer) = self
            .buffer
            .get_mut(self.written_len..self.written_len + USIZE_WIRE_BYTES)
        else {
            eprintln!("MsgWriter::write_payload: Buffer too small to write payload length. written_len: {}, buffer_len: {}", self.written_len, self.buffer.len());
            self.written_len = self.buffer.len();
            return Ok(0);
        };
        UsizeWord::new(full_len).write(payload_len_buffer);
        self.written_len += USIZE_WIRE_BYTES;

        let copy_len = cmp::min(iov_size, full_len);
        if copy_len < full_len {
            eprintln!("MsgWriter::write_payload: Payload will be truncated. Full length: {}, buffer available: {}", full_len, copy_len);
        }
        let Some(payload_buffer) = self
            .buffer
            .get_mut(self.written_len..self.written_len + copy_len)
        else {
            eprintln!("MsgWriter::write_payload: Buffer too small to write payload data. written_len: {}, buffer_len: {}", self.written_len, self.buffer.len());
            self.written_len = self.buffer.len();
            return Ok(0);
        };
        payload_buffer.copy_from_slice(&payload[..copy_len]);
        self.written_len += copy_len;
        Ok(copy_len)
    }

    fn write_cmsg(&mut self, level: i32, c_type: i32, data: &[u8]) -> bool {
        let data_len = data.len();

        let Some(remaining_buf) = self.buffer.get_mut(self.written_len..) else {
            eprintln!("CmsgWriter::write_cmsg: No remaining buffer space at all.");
            return false;
        };
        if remaining_buf.len() < CMSG_HEADER_BYTES {
            eprintln!("CmsgWriter::write_cmsg: Not enough space for cmsg header. remaining: {}, needed: {}", remaining_buf.len(), CMSG_HEADER_BYTES);
            // Fill the remaining buffer with 1s to indicate Imcomplete CMSG header
            remaining_buf.fill(1);
            self.written_len += remaining_buf.len();
            return false;
        }
        CmsgHeader::new(level, c_type, data_len).write(remaining_buf);
        let cursor = CMSG_HEADER_BYTES;

        if remaining_buf.len() < cursor + data_len {
            eprintln!(
                "CmsgWriter::write_cmsg: Not enough space for cmsg data. remaining: {}, needed: {}",
                remaining_buf.len(),
                cursor + data_len
            );
            // Fill the remaining buffer with 1s to indicate Imcomplete CMSG data
            remaining_buf.fill(1);
            self.written_len += remaining_buf.len();
            return false;
        }
        remaining_buf[cursor..cursor + data_len].copy_from_slice(data);
        self.written_len += cursor + data_len;

        true
    }

    fn write_rights(&mut self, num_fds: usize) -> bool {
        let data = UsizeWord::new(num_fds).to_bytes();
        if num_fds == 0 {
            return true;
        }
        self.write_cmsg(libc::SOL_SOCKET, libc::SCM_RIGHTS, &data)
    }

    fn write_credentials(&mut self, credential: &Credential) -> bool {
        let data = Credentials::new(credential.pid, credential.uid, credential.gid).to_bytes();
        self.write_cmsg(libc::SOL_SOCKET, SCM_CREDENTIALS, &data)
    }
}

fn path_buf_to_str(path_buf: &[u8]) -> Result<&str> {
    match std::str::from_utf8(path_buf) {
        Ok("") => Err(Error::new(EINVAL)),
        Ok(s) => Ok(s),
        Err(_) => Err(Error::new(EINVAL)),
    }
}

fn create_token_generator() -> SmallRng {
    let mut seed = <SmallRng as SeedableRng>::Seed::default();
    if let Err(err) = getrandom(seed.as_mut()) {
        panic!("from_entropy failed: {}", err);
    }
    SmallRng::from_seed(seed)
}
fn getrandom(buf: &mut [u8]) -> Result<usize> {
    let fd = libredox::Fd::open(
        "/scheme/rand",
        libredox::flag::O_RDONLY | libredox::flag::O_CLOEXEC,
        0,
    )?;
    Ok(fd.read(buf)?)
}
