// src/runtime/bgload.rs — models, meshes and textures decoded off the game thread.
//
// `gltf_load(path, 1)`, `txm_load(path, 1)` and `txm_tex(path, 1)` answer -2 while a
// background thread reads and decodes the file, then the handle (or -1). Unpacking a
// monster's model and PNGs takes up to half a second in the browser; done on the game
// thread, every new monster froze the game.

use super::texmesh::TxMesh;
use crate::gfx::depth::TexData;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub(super) enum Done {
    #[cfg(feature = "game")]
    /// the model, and each textured mesh's texture
    Gltf(Box<ling_physics::gltf::GltfModel>, Vec<(usize, Arc<TexData>)>),
    Mesh(TxMesh),
    Tex(TexData),
    Failed,
}

/// `None`: still decoding.
fn jobs() -> &'static Mutex<HashMap<String, Option<Done>>> {
    static JOBS: OnceLock<Mutex<HashMap<String, Option<Done>>>> = OnceLock::new();
    JOBS.get_or_init(Default::default)
}

/// The finished job `key`, or `None` while it runs. The first call starts it.
pub(super) fn poll(key: String, job: impl FnOnce() -> Done + Send + 'static) -> Option<Done> {
    {
        let mut j = jobs().lock().unwrap_or_else(|e| e.into_inner());
        match j.get(&key) {
            Some(None) => return None,
            Some(Some(_)) => return j.remove(&key).flatten(),
            None => {
                j.insert(key.clone(), None);
            },
        }
    }
    let run = move || {
        // a panic in a decoder must not leave the job pending for ever
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).unwrap_or(Done::Failed);
        jobs().lock().unwrap_or_else(|e| e.into_inner()).insert(key, Some(done));
    };
    #[cfg(any(not(target_arch = "wasm32"), target_feature = "atomics"))]
    rayon::spawn(run);
    #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
    run();
    None
}

/// How a job gets its file: the bytes at hand (browser), else read from disk by the job.
pub(super) struct Source {
    #[cfg(target_arch = "wasm32")]
    bytes: Vec<u8>,
    #[cfg(not(target_arch = "wasm32"))]
    paths: Vec<std::path::PathBuf>,
}

impl Source {
    /// `None`: not streamed in yet (now requested).
    pub(super) fn new(interp: &super::Interpreter, path: &str) -> Option<Source> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = interp;
            let bytes = crate::assets::get(path);
            if bytes.is_none() {
                crate::assets::request(path);
            }
            bytes.map(|bytes| Source { bytes })
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut paths = vec![std::path::PathBuf::from(path)];
            paths.extend(interp.source_dir.as_ref().map(|d| d.join(path)));
            Some(Source { paths })
        }
    }

    pub(super) fn read(self) -> Option<Vec<u8>> {
        #[cfg(target_arch = "wasm32")]
        return Some(self.bytes);
        #[cfg(not(target_arch = "wasm32"))]
        self.paths.iter().find_map(|p| std::fs::read(p).ok())
    }
}
