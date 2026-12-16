use super::{BinaryMode, ClientError, DaemonClient, Reply, new_request_id, response_timeout};
use paseo_protocol::{
    FileBeginMetadata, FileExplorerResponsePayload, FileTransferEncoding, FileTransferFrame,
    SessionInboundMessage, SessionOutboundMessage,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileBytes {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub size: u64,
    pub encoding: FileTransferEncoding,
    pub modified_at: String,
    pub revision: Option<String>,
    pub file_name: Option<String>,
}

impl DaemonClient {
    /// Request a binary stream, accepting inline text or base64 from older daemons.
    pub async fn read_file_bytes(
        &mut self,
        cwd: &str,
        path: &str,
        max_bytes: Option<u64>,
    ) -> Result<FileBytes, ClientError> {
        let id = new_request_id();
        let mut message = crate::read_file_request(&id, cwd, path, max_bytes);
        let SessionInboundMessage::FileExplorer(request) = &mut message else {
            unreachable!("read_file_request builds a file explorer request")
        };
        request.accept_binary = Some(true);
        let deadline = response_timeout(&message, self.request_timeout);
        self.send(message).await?;
        let reply = self
            .read_response_within(&id, deadline, None, BinaryMode::File(max_bytes))
            .await;
        match self.note_transport(reply)? {
            Reply::File(file) => Ok(file),
            Reply::Session(SessionOutboundMessage::FileExplorerResponse { payload }) => {
                FileBytes::inline(*payload, max_bytes)
            }
            _ => Err(ClientError::protocol("expected file explorer response")),
        }
    }
}

impl FileBytes {
    fn begin(meta: FileBeginMetadata, limit: Option<u64>) -> Result<Self, ClientError> {
        if limit.is_some_and(|max| meta.size > max) {
            return Err(ClientError::protocol("File is too large to display"));
        }
        Ok(Self {
            bytes: Vec::new(),
            mime: meta.mime,
            size: meta.size,
            encoding: meta.encoding,
            modified_at: meta.modified_at,
            revision: meta.revision,
            file_name: meta.file_name,
        })
    }

    fn finish(self) -> Result<Self, ClientError> {
        if self.bytes.len() as u64 != self.size {
            return Err(ClientError::protocol("file size mismatch"));
        }
        Ok(self)
    }

    pub(super) fn receive(
        active: &mut Option<Self>,
        frame: FileTransferFrame,
        limit: Option<u64>,
    ) -> Result<Option<Self>, ClientError> {
        match frame {
            FileTransferFrame::Begin { metadata, .. } if active.is_none() => {
                *active = Some(Self::begin(metadata, limit)?);
            }
            FileTransferFrame::Chunk { payload, .. } => {
                let file = active
                    .as_mut()
                    .ok_or_else(|| ClientError::protocol("chunk before file begin"))?;
                if payload.len() as u64 > file.size - file.bytes.len() as u64 {
                    return Err(ClientError::protocol("file exceeds declared size"));
                }
                file.bytes.extend(payload);
            }
            FileTransferFrame::End { .. } => {
                return active
                    .take()
                    .ok_or_else(|| ClientError::protocol("end before file begin"))?
                    .finish()
                    .map(Some);
            }
            _ => return Err(ClientError::protocol("duplicate file begin")),
        }
        Ok(None)
    }

    fn inline(
        payload: FileExplorerResponsePayload,
        limit: Option<u64>,
    ) -> Result<Self, ClientError> {
        if let Some(error) = payload.error {
            return Err(ClientError::protocol(error));
        }
        let file = payload
            .file
            .ok_or_else(|| ClientError::protocol("missing file"))?;
        let encoding = match file.encoding.as_str() {
            "utf-8" => FileTransferEncoding::Utf8,
            "base64" => FileTransferEncoding::Binary,
            _ => {
                return Err(ClientError::protocol(
                    "daemon did not provide inline file bytes",
                ));
            }
        };
        let mut result = Self::begin(
            FileBeginMetadata {
                mime: file
                    .mime_type
                    .unwrap_or_else(|| "application/octet-stream".into()),
                size: file.size,
                encoding,
                modified_at: file.modified_at,
                revision: file.revision,
                file_name: None,
            },
            limit,
        )?;
        let content = file
            .content
            .ok_or_else(|| ClientError::protocol("missing file content"))?;
        result.bytes = match encoding {
            FileTransferEncoding::Utf8 => content.into_bytes(),
            FileTransferEncoding::Binary => decode_base64(&content)?,
        };
        result.finish()
    }
}

fn decode_base64(text: &str) -> Result<Vec<u8>, ClientError> {
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in text.trim_end_matches('=').bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(ClientError::protocol("invalid base64 file")),
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
        }
    }
    if bits == 6 || buffer & ((1 << bits) - 1) != 0 {
        return Err(ClientError::protocol("invalid base64 file"));
    }
    Ok(bytes)
}
