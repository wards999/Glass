//! Auto resolution without the virtual display (§5e, m5-test74): each
//! captured frame shrunk on the GPU, with the D3D11 video processor (as the
//! viewer draws), to the size sent, before NVENC. The capture stays at the
//! screen's own size; the viewer scales the smaller picture back up, as it
//! does for a virtual display's smaller size. Input is unaffected (its
//! positions are fractions of the picture).
//!
//! One output texture, reused; input views cached per captured texture
//! (the capture's pool): nothing allocated per frame once running.

use super::Res;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};

/// Input views kept (the capture's frame pool is a few textures).
const VIEWS: usize = 8;

pub struct Scaler {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    out: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    views: Vec<(usize, ID3D11VideoProcessorInputView)>,
    src: (u32, u32),
    pub dst: (u32, u32),
    /// Frames shrunk.
    pub frames: u64,
}

impl Scaler {
    /// From `src` (the captured size) to `dst`, both BGRA.
    pub fn new(device: &ID3D11Device, src: (u32, u32), dst: (u32, u32)) -> Res<Self> {
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: src.0,
            InputHeight: src.1,
            OutputFrameRate: rate,
            OutputWidth: dst.0,
            OutputHeight: dst.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        unsafe {
            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = device.GetImmediateContext()?.cast()?;
            let en = vdev.CreateVideoProcessorEnumerator(&desc)?;
            let vp = vdev.CreateVideoProcessor(&en, 0)?;
            // Scaling only: nothing else touches the picture.
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            if let Ok(v1) = vctx.cast::<ID3D11VideoContext1>() {
                v1.VideoProcessorSetStreamColorSpace1(
                    &vp,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                v1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            }
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src.0 as i32,
                bottom: src.1 as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dst.0 as i32,
                bottom: dst.1 as i32,
            };
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst_rect));
            let tdesc = D3D11_TEXTURE2D_DESC {
                Width: dst.0,
                Height: dst.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut out = None;
            device.CreateTexture2D(&tdesc, None, Some(&mut out))?;
            let out = out.ok_or("no output texture")?;
            let odesc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ov = None;
            vdev.CreateVideoProcessorOutputView(&out, &en, &odesc, Some(&mut ov))?;
            Ok(Self {
                vdev,
                vctx,
                en,
                vp,
                out,
                out_view: ov.ok_or("no output view")?,
                views: Vec::with_capacity(VIEWS),
                src,
                dst,
                frames: 0,
            })
        }
    }

    /// `tex` (the captured size) shrunk into the output texture, which stays
    /// valid until the next call.
    pub fn scale(&mut self, tex: &ID3D11Texture2D) -> Res<&ID3D11Texture2D> {
        let id = tex.as_raw() as usize;
        let input = match self.views.iter().find(|(t, _)| *t == id) {
            Some((_, v)) => v.clone(),
            None => {
                let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut v = None;
                unsafe {
                    self.vdev
                        .CreateVideoProcessorInputView(tex, &self.en, &desc, Some(&mut v))?
                };
                let v = v.ok_or("no input view")?;
                if self.views.len() >= VIEWS {
                    self.views.clear(); // a new capture: its own textures
                }
                self.views.push((id, v.clone()));
                v
            }
        };
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(input)),
            ..Default::default()
        };
        let streams = [stream];
        let r = unsafe {
            self.vctx
                .VideoProcessorBlt(&self.vp, &self.out_view, 0, &streams)
        };
        let [s] = streams;
        drop(std::mem::ManuallyDrop::into_inner(s.pInputSurface));
        r?;
        self.frames += 1;
        Ok(&self.out)
    }

    /// For the results.
    pub fn line(&self) -> String {
        format!(
            "auto resolution without the virtual display: sent at {}x{}, shrunk on the GPU from {}x{} ({} frames)",
            self.dst.0, self.dst.1, self.src.0, self.src.1, self.frames
        )
    }
}
