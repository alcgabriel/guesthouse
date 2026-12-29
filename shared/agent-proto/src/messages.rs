use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    #[serde(default)]
    pub features: Vec<String>,
    pub max_streams: u32,
    pub initial_window: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum OpenRequest {
    Exec {
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(default)]
        admin: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    CpIn {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
    },
    CpOut {
        path: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecError {
    Timeout,
    VmNotRunning,
    AgentUnreachable,
    StartFailed,
    NoDesktopSession,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: Option<i64>,
    pub error: Option<ExecError>,
    pub duration_ms: u64,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub truncated: bool,
}

impl ExecResult {
    pub fn failed(error: ExecError, duration_ms: u64) -> Self {
        Self {
            exit_code: None,
            error: Some(error),
            duration_ms,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpResult {
    pub bytes: u64,
    pub error: Option<String>,
}

/// Maps an `ExecResult` to the CLI exit code:
/// - `0..=122`: passed through directly from the guest command
/// - `123`: guest exit code did not fit in `0..=122` (full code stays in JSON)
/// - `124`: timeout
/// - `125`: VM not running, agent unreachable, or failed to start
pub fn cli_exit_code(result: &ExecResult) -> u8 {
    match result.error {
        Some(ExecError::Timeout) => 124,
        Some(
            ExecError::VmNotRunning
            | ExecError::AgentUnreachable
            | ExecError::StartFailed
            | ExecError::NoDesktopSession,
        ) => 125,
        None => match result.exit_code {
            Some(code) if (0..=122).contains(&code) => code as u8,
            _ => 123,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_result(code: Option<i64>) -> ExecResult {
        ExecResult {
            exit_code: code,
            error: None,
            duration_ms: 10,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
        }
    }

    #[test]
    fn cli_exit_code_maps_windows_and_reserved_codes() {
        assert_eq!(cli_exit_code(&ok_result(Some(0))), 0);
        assert_eq!(cli_exit_code(&ok_result(Some(42))), 42);
        assert_eq!(cli_exit_code(&ok_result(Some(122))), 122);
        assert_eq!(cli_exit_code(&ok_result(Some(123))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(124))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(125))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(256))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(0xC000_0005))), 123);
        assert_eq!(cli_exit_code(&ok_result(Some(-1))), 123);
        assert_eq!(cli_exit_code(&ok_result(None)), 123);

        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::Timeout, 5)), 124);
        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::VmNotRunning, 0)), 125);
        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::AgentUnreachable, 0)), 125);
        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::StartFailed, 0)), 125);
        assert_eq!(cli_exit_code(&ExecResult::failed(ExecError::NoDesktopSession, 0)), 125);
    }

    #[test]
    fn exec_result_json_has_no_timed_out_field() {
        let res = ExecResult::failed(ExecError::Timeout, 1234);
        let val = serde_json::to_value(&res).unwrap();
        assert_eq!(val["exit_code"], serde_json::Value::Null);
        assert_eq!(val["error"], "timeout");
        assert!(val.get("timed_out").is_none());
    }

    #[test]
    fn open_request_round_trips() {
        let req = OpenRequest::Exec {
            argv: vec!["cmd".into(), "/c".into(), "echo hi".into()],
            cwd: Some("C:\\work".into()),
            env: BTreeMap::from([("FOO".into(), "bar".into())]),
            admin: true,
            timeout_ms: Some(10_000),
        };
        let raw = serde_json::to_vec(&req).unwrap();
        let decoded: OpenRequest = serde_json::from_slice(&raw).unwrap();
        assert_eq!(decoded, req);

        let cp = OpenRequest::CpIn { path: "C:\\work\\a.bin".into(), mode: Some(0o644), size: Some(4096) };
        let decoded_cp: OpenRequest = serde_json::from_slice(&serde_json::to_vec(&cp).unwrap()).unwrap();
        assert_eq!(decoded_cp, cp);
    }
}
