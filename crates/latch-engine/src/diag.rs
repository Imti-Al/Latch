//! Hook-path diagnostics, enabled by `LATCH_DUMP=<dir>`: one frame read back as source pixels and
//! converted NV12, plus a per-frame timestamp log. CPU readback is diagnostic only.

use std::io::Write;
use std::path::PathBuf;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

pub const DUMP_FRAME: u64 = 120;

pub struct Diag {
    dir: PathBuf,
    /// GPU-side copies of source frames, written out after capture (no readback stalls).
    stash: Vec<ID3D11Texture2D>,
    frames: Vec<(i64, i64)>,
}

impl Diag {
    pub fn from_env() -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("LATCH_DUMP")?);
        std::fs::create_dir_all(&dir).ok()?;
        Some(Self {
            dir,
            stash: Vec::new(),
            frames: Vec::new(),
        })
    }

    /// `stamp` is the hook's grid timestamp, `received` the engine's QPC time (both 100 ns).
    pub fn frame(&mut self, stamp: i64, received: i64) {
        self.frames.push((stamp, received));
    }

    /// Keeps a bit-exact GPU copy of `texture` (a ~30 us copy, so capture timing is unaffected).
    pub fn stash(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
    ) -> Result<(), String> {
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut description) };
        description.BindFlags = 0;
        description.MiscFlags = 0;
        let mut copy = None;
        unsafe { device.CreateTexture2D(&description, None, Some(&mut copy)) }
            .map_err(|error| error.to_string())?;
        let copy = copy.ok_or_else(|| "no stash texture".to_owned())?;
        unsafe { context.CopyResource(&copy, texture) };
        self.stash.push(copy);
        Ok(())
    }

    pub fn write_stash(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<(), String> {
        for texture in &self.stash {
            self.dump("quality", device, context, texture, true)?;
        }
        Ok(())
    }

    pub fn dump(
        &self,
        name: &str,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
        append: bool,
    ) -> Result<(), String> {
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut description) };
        let staging_description = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..description
        };
        let mut staging = None;
        unsafe { device.CreateTexture2D(&staging_description, None, Some(&mut staging)) }
            .map_err(|error| error.to_string())?;
        let staging = staging.ok_or_else(|| "no staging texture".to_owned())?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            context.CopyResource(&staging, texture);
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|error| error.to_string())?;
        }
        let (row_bytes, rows) = if description.Format == DXGI_FORMAT_NV12 {
            (description.Width, description.Height * 3 / 2)
        } else {
            (description.Width * 4, description.Height)
        };
        let mut data = Vec::with_capacity(row_bytes as usize * rows as usize);
        for row in 0..rows {
            let line = unsafe {
                std::slice::from_raw_parts(
                    mapped
                        .pData
                        .cast::<u8>()
                        .add(row as usize * mapped.RowPitch as usize),
                    row_bytes as usize,
                )
            };
            data.extend_from_slice(line);
        }
        unsafe { context.Unmap(&staging, 0) };
        let file = format!(
            "{name}-{}x{}-dxgi{}.raw",
            description.Width, description.Height, description.Format.0
        );
        // `append` keeps one growing file of consecutive frames (quality measurement).
        let path = self.dir.join(file);
        if append {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| file.write_all(&data))
                .map_err(|error| error.to_string())
        } else {
            std::fs::write(path, data).map_err(|error| error.to_string())
        }
    }
}

impl Drop for Diag {
    fn drop(&mut self) {
        let Ok(mut file) = std::fs::File::create(self.dir.join("frames.csv")) else {
            return;
        };
        let _ = writeln!(file, "stamp_100ns,received_100ns");
        for (stamp, received) in &self.frames {
            let _ = writeln!(file, "{stamp},{received}");
        }
    }
}
