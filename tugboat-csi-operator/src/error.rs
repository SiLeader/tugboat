use thiserror::Error;
use tonic::Code;

use crate::ControllerCapability;

#[derive(Debug, Error)]
pub enum Error {
    #[error("Grpc transport error: {0}")]
    GrpcTransport(#[from] tonic::transport::Error),
    #[error("Timed out connecting to CSI endpoint")]
    SocketConnectionTimeout,
    #[error("Invalid CSI endpoint / socket path: {0}")]
    InvalidSocketPath(String),
    #[error(
        "Insecure HTTP CSI endpoint is disallowed (set allow_insecure_http = true to permit): {0}"
    )]
    InsecureHttpDisallowed(String),
    #[error("CSI TLS configuration error: {0}")]
    Tls(String),
    #[error("Invalid CSI volume name: {0}")]
    InvalidVolumeName(String),
    #[error("Invalid CSI snapshot name: {0}")]
    InvalidSnapshotName(String),
    #[error("Invalid CSI requested capacity bytes: {0}")]
    InvalidCapacityBytes(i64),
    #[error("CSI access mode list cannot be empty")]
    MissingAccessModes,
    #[error("Timed out waiting for CSI RPC response")]
    RpcTimeout,
    #[error("Target path already exists")]
    TargetPathAlreadyExists,
    #[error("Target path not found")]
    TargetPathNotFound,
    #[error("Volume already exists")]
    VolumeAlreadyExists,
    #[error("Volume not found")]
    VolumeNotFound,
    #[error("Snapshot already exists")]
    SnapshotAlreadyExists,
    #[error("Snapshot not found")]
    SnapshotNotFound,
    #[error("CreateVolume response is missing volume details")]
    MissingVolume,
    #[error("CSI response is missing volume ID")]
    MissingVolumeId,
    #[error("CreateSnapshot response is missing snapshot details")]
    MissingSnapshot,
    #[error("CSI response is missing snapshot ID")]
    MissingSnapshotId,
    #[error("CSI controller capability is not supported: {0:?}")]
    UnsupportedControllerCapability(ControllerCapability),
    #[error("Failed precondition")]
    FailedPrecondition,
    #[error("CSI RPC '{operation}' failed ({code:?}): {message}")]
    Rpc {
        operation: String,
        code: Code,
        message: String,
    },
    #[error("Grpc error: {0}")]
    Grpc(tonic::Status),
}

impl Error {
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RpcTimeout | Self::SocketConnectionTimeout | Self::GrpcTransport(_) => true,
            Self::Rpc { code, .. } => matches!(
                code,
                Code::Cancelled
                    | Code::Aborted
                    | Code::DeadlineExceeded
                    | Code::ResourceExhausted
                    | Code::Unavailable
                    | Code::Unknown
                    | Code::Internal
            ),
            Self::Grpc(status) => matches!(
                status.code(),
                Code::Cancelled
                    | Code::Aborted
                    | Code::DeadlineExceeded
                    | Code::ResourceExhausted
                    | Code::Unavailable
                    | Code::Unknown
                    | Code::Internal
            ),
            _ => false,
        }
    }

    pub fn is_retryable_for_delete(&self) -> bool {
        if self.is_retryable() {
            return true;
        }
        matches!(
            self,
            Self::FailedPrecondition
                | Self::Rpc {
                    code: Code::FailedPrecondition,
                    ..
                }
        )
    }

    pub fn grpc_code(&self) -> Option<Code> {
        match self {
            Self::Rpc { code, .. } => Some(*code),
            Self::Grpc(status) => Some(status.code()),
            Self::RpcTimeout => Some(Code::DeadlineExceeded),
            Self::TargetPathAlreadyExists
            | Self::VolumeAlreadyExists
            | Self::SnapshotAlreadyExists => Some(Code::AlreadyExists),
            Self::TargetPathNotFound | Self::VolumeNotFound | Self::SnapshotNotFound => {
                Some(Code::NotFound)
            }
            Self::FailedPrecondition => Some(Code::FailedPrecondition),
            _ => None,
        }
    }
}
