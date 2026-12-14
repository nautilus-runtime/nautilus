//! libcontainer uses clone3 inside our multithreaded daemon. A child can
//! inherit std::env's read lock from a thread that no longer exists in it.
use libcontainer::workload::{
    default::DefaultExecutor, Executor, ExecutorError, ExecutorSetEnvsError,
    ExecutorValidationError,
};
use oci_spec::runtime::Spec;
use std::{collections::HashMap, ffi::CString};

#[derive(Clone)]
pub(super) struct ChildExecutor;

impl Executor for ChildExecutor {
    fn validate(&self, spec: &Spec) -> Result<(), ExecutorValidationError> {
        DefaultExecutor {}.validate(spec)
    }

    fn exec(&self, spec: &Spec) -> Result<(), ExecutorError> {
        DefaultExecutor {}.exec(spec)
    }

    fn setup_envs(&self, envs: HashMap<String, String>) -> Result<(), ExecutorSetEnvsError> {
        let invalid = || ExecutorSetEnvsError::Other("invalid OCI environment entry".into());
        let failed = || ExecutorSetEnvsError::SetEnvs(std::io::Error::last_os_error().into());
        // SAFETY: the builder invokes this only inside its single-threaded
        // init/tenant child with a private address space, before execvp.
        if unsafe { libc::clearenv() } != 0 {
            return Err(failed());
        }
        for (key, value) in envs {
            if key.is_empty() || key.contains('=') {
                return Err(invalid());
            }
            let key = CString::new(key).map_err(|_| invalid())?;
            let value = CString::new(value).map_err(|_| invalid())?;
            // SAFETY: same child-only invariant. setenv copies both strings.
            if unsafe { libc::setenv(key.as_ptr(), value.as_ptr(), 1) } != 0 {
                return Err(failed());
            }
        }
        Ok(())
    }
}
