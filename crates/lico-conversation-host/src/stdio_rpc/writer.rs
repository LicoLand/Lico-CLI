use super::*;

/// The single stdout writer shared by every frame producer of this process.
pub(crate) struct StdioRpcWriter<W> {
    inner: Mutex<W>,
}

impl<W: Write> StdioRpcWriter<W> {
    pub(crate) fn new(writer: W) -> Self {
        Self {
            inner: Mutex::new(writer),
        }
    }

    /// Recover the underlying writer once every producer released it.
    pub(crate) fn into_writer(self) -> io::Result<W> {
        self.inner
            .into_inner()
            .map_err(|_| io::Error::other("stdio RPC writer lock failed"))
    }

    /// The underlying writer, for tests that inspect what was written.
    #[cfg(test)]
    pub(crate) fn lock_for_test(&self) -> std::sync::MutexGuard<'_, W> {
        self.inner.lock().expect("stdio RPC writer lock")
    }
    /// Writes one whole bounded JSON line, or reports that it exceeds its bound.
    ///
    /// `Ok(false)` means no bytes were written.
    pub(crate) fn write_frame(&self, max_bytes: usize, frame: &Value) -> io::Result<bool> {
        let Some(encoded) = encode_stdio_rpc_frame(frame, max_bytes)? else {
            return Ok(false);
        };
        let mut writer = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("stdio RPC writer lock failed"))?;
        writer.write_all(&encoded)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        Ok(true)
    }
}
