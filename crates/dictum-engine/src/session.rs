use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use ort::environment::Environment;
use ort::session::Session;
use ort::session::builder::{AutoDevicePolicy, GraphOptimizationLevel};

use crate::Device;

/// The process-wide ONNX Runtime environment. `ort` allows only one per
/// process, and sessions are built against it, so it lives for the whole run.
fn environment() -> ort::Result<&'static Environment> {
    static ENV: OnceLock<Result<Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| ort::init().with_name("dictum").build().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| ort::Error::new(e.clone()))
}

pub(crate) fn init_runtime() {
    let _ = environment();
}

pub(crate) enum Source<'a> {
    File(&'a Path),
    Memory(&'a [u8]),
}

/// Builds an ONNX Runtime session tuned for low-latency, single-stream inference.
///
/// Pass `dynamic_shapes = true` for models whose sequence length varies every call (encoder):
/// ONNX Runtime's memory-pattern planner hurts rather than helps when shapes change each run.
/// Models with fixed single-frame shapes (decoder, VAD) should pass `false`.
pub(crate) fn build(
    source: Source<'_>,
    threads: usize,
    device: Device,
    dynamic_shapes: bool,
) -> Result<Session> {
    let built: ort::Result<Session> = (|| {
        let mut builder = Session::builder(environment()?)?
            // ort defaults to automatic EP selection, which on macOS always adds CoreML, even for
            // CPU sessions: ~3x the memory and slow, shape-dependent recompiles. Accelerators are
            // only used when requested below; explicitly registered EPs take precedence anyway.
            .with_auto_device(AutoDevicePolicy::PreferCPU)?
            .with_optimization_level(GraphOptimizationLevel::Level3)?
            .with_inter_threads(1)?;
        if dynamic_shapes {
            builder = builder.with_memory_pattern(false)?;
        }
        #[cfg(target_arch = "x86_64")]
        if device == Device::Cpu {
            // Avoid 16-bit U8S8 accumulator overflow on x86-64 CPUs without AVX-VNNI.
            builder = builder.with_precise_qmm()?;
        }
        if threads > 0 {
            builder = builder.with_intra_threads(threads)?;
        }
        if device == Device::Gpu {
            builder = with_gpu(builder)?;
        }
        match source {
            Source::File(path) => builder.commit_from_file(path),
            Source::Memory(bytes) => builder.commit_from_memory(bytes),
        }
    })();
    built.with_context(|| match source {
        Source::File(path) => format!("failed to load ONNX model {}", path.display()),
        Source::Memory(_) => "failed to load embedded ONNX model".to_string(),
    })
}

#[cfg(windows)]
fn with_gpu(
    builder: ort::session::builder::SessionBuilder,
) -> ort::Result<ort::session::builder::SessionBuilder> {
    // DirectML requires sequential execution without memory patterns.
    Ok(builder
        .with_parallel_execution(false)?
        .with_memory_pattern(false)?
        .with_execution_providers([ort::ep::DirectML::default().build()])?)
}

#[cfg(target_os = "macos")]
fn with_gpu(
    builder: ort::session::builder::SessionBuilder,
) -> ort::Result<ort::session::builder::SessionBuilder> {
    Ok(builder.with_execution_providers([ort::ep::CoreML::default().build()])?)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn with_gpu(
    builder: ort::session::builder::SessionBuilder,
) -> ort::Result<ort::session::builder::SessionBuilder> {
    log::warn!("GPU inference is not supported on this platform; using the CPU");
    Ok(builder)
}
