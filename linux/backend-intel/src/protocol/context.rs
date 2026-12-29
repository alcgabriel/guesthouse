//! Re-exports shared OS-free Intel context parser from `guesthouse-surface-data-core`.

pub use guesthouse_surface_data_core::intel::context::*;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::protocol::bytes::put_dword;

    /// Context data with a few arbitrary fields set: a count, a process, the GPU address flag and a
    /// context type.
    pub fn some_context() -> Vec<u8> {
        let mut data = vec![0u8; SIZE];
        put_dword(&mut data, at::HW_CONTEXT_ID_COUNT, 1);
        put_dword(&mut data, at::PROCESS_ID, 4242);
        data[at::GPU_VA_CONTEXT] = 1;
        put_dword(&mut data, at::UMD_CONTEXT_TYPE, 3);
        data
    }
}
