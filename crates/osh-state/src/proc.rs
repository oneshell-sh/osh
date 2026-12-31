//! Process, background job, private FD, and executable launch state.

pub mod fd_ops;
pub mod job_ops;
pub(crate) mod jobs;
pub mod launch_error;
pub mod private_fd;
