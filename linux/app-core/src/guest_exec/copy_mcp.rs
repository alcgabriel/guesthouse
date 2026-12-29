//! One try of a single-file copy, over whatever leads to the guest's agent.

use crate::guest_exec::clock::CopyWait;
use crate::guest_exec::connect::{GuestConnector, GuestStream, WireMode};
use crate::guest_exec::copy::CpOptions;
use crate::guest_exec::copy_fs::cp_failed;
use crate::guest_exec::v2_client::encode_open_for_mode;
use guesthouse_guest_exec::{CpResult, ExecError, OpenKind};
use std::time::Instant;

/// Bounds connection and handshake with [`CopyWait`], which ends once OPEN is about to go out, so what
/// began in time has all the time it needs.
pub(super) fn try_copy<T>(
    connector: &dyn GuestConnector,
    kind: &OpenKind,
    options: &CpOptions,
    wait_until: Option<Instant>,
    state: &mut T,
    run_v1: impl FnOnce(&mut dyn GuestStream, &[u8], &mut T, &mut CopyWait) -> CpResult,
    run_v2: impl FnOnce(&mut dyn GuestStream, &[u8], &mut T) -> CpResult,
) -> CpResult {
    let wire_mode = connector.wire_mode();
    let open = match encode_open_for_mode(wire_mode, kind) {
        Ok(open) => open,
        Err(error) => return cp_failed(ExecError::StartFailed, error.to_string()),
    };
    let mut wait_try = match CopyWait::start(wait_until, &options.cancel) {
        Ok(wait_try) => wait_try,
        Err(result) => return result,
    };
    let mut stream = match connector.connect() {
        Ok(stream) => stream,
        Err(error) => return wait_try.end(cp_failed(error.error, error.message)),
    };
    let result = match wire_mode {
        WireMode::V1Direct => run_v1(&mut *stream, &open, state, &mut wait_try),
        WireMode::V2Broker => match wait_try.open() {
            Ok(()) => run_v2(&mut *stream, &open, state),
            Err(result) => result,
        },
    };
    let _ = stream.shutdown_both();
    wait_try.end(result)
}
