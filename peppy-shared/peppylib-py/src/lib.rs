use pyo3::prelude::*;

mod clock;
mod codec;
mod config;
mod core_node;
mod datastore;
mod messaging;
mod names;
mod py_future;
mod runtime;
mod services;
mod testing;

/// Python module implemented in Rust.
/// The function name must match `lib.name` in Cargo.toml.
#[pymodule]
#[expect(
    clippy::used_underscore_items,
    reason = "the name of the function is the name of the Python module"
)]
fn _peppylib(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add(
        "__version__",
        option_env!("PEPPY_GIT_TAG").unwrap_or("0.0.1"),
    )?;
    py_future::register_interpreter_exit_gate(m.py())?;
    codec::register(m)?;
    config::register(m)?;
    core_node::register(m)?;
    messaging::register(m)?;
    names::register(m)?;
    runtime::register(m)?;
    services::register(m)?;
    testing::register(m)?;
    Ok(())
}
