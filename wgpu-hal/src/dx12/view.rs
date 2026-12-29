use windows::Win32::Graphics::{Direct3D12, Dxgi};

use crate::auxil;

pub(super) struct ViewDescriptor {
    dimension: wgt::TextureViewDimension,
    pub aspects: crate::FormatAspects,
    pub rtv_dsv_format: Dxgi::Common::DXGI_FORMAT,
    srv_uav_format: Option<Dxgi::Common::DXGI_FORMAT>,
    multisampled: bool,
    array_layer_base: u32,
    array_layer_count: u32,
    mip_level_base: u32,
    mip_level_count: u32,
    swizzle: wgt::TextureComponentSwizzle,
    plane_slice_override: Option<u32>,
}

impl crate::TextureViewDescriptor<'_> {
    pub(super) fn to_internal(&self, texture: &super::Texture) -> ViewDescriptor {
        let aspects = crate::FormatAspects::new(texture.format, self.range.aspect);

        ViewDescriptor {
            dimension: self.dimension,
            aspects,
            rtv_dsv_format: auxil::dxgi::conv::map_texture_format(self.format),
            srv_uav_format: auxil::dxgi::conv::map_texture_format_for_srv_uav(self.format, aspects),
            multisampled: texture.sample_count > 1,
            mip_level_base: self.range.base_mip_level,
            mip_level_count: self.range.mip_level_count.unwrap_or(!0),
            array_layer_base: self.range.base_array_layer,
            array_layer_count: self.range.array_layer_count.unwrap_or(!0),
            swizzle: self.swizzle,
            plane_slice_override: texture.plane_slice_override(),
        }
    }
}

fn aspects_to_plane(aspects: crate::FormatAspects) -> u32 {
    match aspects {
        crate::FormatAspects::STENCIL => 1,
        crate::FormatAspects::PLANE_1 => 1,
        crate::FormatAspects::PLANE_2 => 2,
        _ => 0,
    }
}

impl ViewDescriptor {
    pub(super) fn plane_slice(&self) -> u32 {
        self.plane_slice_override
            .unwrap_or_else(|| aspects_to_plane(self.aspects))
    }
}

/// The subresources that a render pass attaches through a view: one mip level of
/// one plane, in one or more consecutive array layers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct AttachedSubresources {
    first: u32,
    layer_count: u32,
    layer_stride: u32,
    plane_stride: u32,
}

impl AttachedSubresources {
    /// Splits the subresources of a depth-stencil view into the planes to discard.
    ///
    /// `DiscardResource` requires the `DEPTH_WRITE` state, so planes that `usage`
    /// attaches as read-only are left out.
    pub(super) fn depth_stencil_planes(
        self,
        aspects: crate::FormatAspects,
        usage: wgt::TextureUses,
        discard_depth: bool,
        discard_stencil: bool,
    ) -> impl Iterator<Item = Self> {
        let has_depth = aspects.contains(crate::FormatAspects::DEPTH);
        let depth = has_depth && discard_depth && usage.contains(wgt::TextureUses::DEPTH_WRITE);
        let stencil = aspects.contains(crate::FormatAspects::STENCIL)
            && discard_stencil
            && usage.contains(wgt::TextureUses::STENCIL_WRITE);

        // A stencil-only view already starts at the stencil plane.
        let stencil_first = self.first + if has_depth { self.plane_stride } else { 0 };
        [
            depth.then_some(self),
            stencil.then_some(Self {
                first: stencil_first,
                ..self
            }),
        ]
        .into_iter()
        .flatten()
    }

    fn regions(self) -> impl Iterator<Item = Direct3D12::D3D12_DISCARD_REGION> {
        (0..self.layer_count).map(move |layer| Direct3D12::D3D12_DISCARD_REGION {
            NumRects: 0,
            pRects: core::ptr::null(),
            FirstSubresource: self.first + layer * self.layer_stride,
            NumSubresources: 1,
        })
    }

    /// # Safety
    ///
    /// The subresources must belong to `resource`, and be in the `RENDER_TARGET`
    /// or `DEPTH_WRITE` state on `list`.
    pub(super) unsafe fn discard(
        self,
        list: &Direct3D12::ID3D12GraphicsCommandList,
        resource: &Direct3D12::ID3D12Resource,
    ) {
        for region in self.regions() {
            unsafe { list.DiscardResource(resource, Some(&region)) };
        }
    }
}

impl ViewDescriptor {
    /// The number of layers that a render pass attaches, which is one for views that are
    /// not arrays, whatever their layer range.
    fn attached_layer_count(&self, texture_layer_count: u32) -> u32 {
        match self.dimension {
            wgt::TextureViewDimension::D1 | wgt::TextureViewDimension::D2 => 1,
            _ => self
                .array_layer_count
                .min(texture_layer_count - self.array_layer_base),
        }
    }

    pub(super) fn discardable_subresources(
        &self,
        texture: &super::Texture,
        usage: wgt::TextureUses,
    ) -> Option<AttachedSubresources> {
        let is_attachment = usage.intersects(
            wgt::TextureUses::COLOR_TARGET
                | wgt::TextureUses::DEPTH_WRITE
                | wgt::TextureUses::STENCIL_WRITE,
        );
        // All depth slices of a 3D texture share one subresource, so discarding
        // the attached slice would discard the others too.
        if !is_attachment || self.dimension == wgt::TextureViewDimension::D3 {
            return None;
        }

        // Other queues may read the texels of these textures that a pass does not
        // write, but a discard writes all of them.
        let shared_access = Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS
            | Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER;
        let flags = unsafe { texture.resource.GetDesc() }.Flags;
        if (flags & shared_access) != Direct3D12::D3D12_RESOURCE_FLAG_NONE {
            return None;
        }

        Some(AttachedSubresources {
            first: texture.calc_subresource(
                self.mip_level_base,
                self.array_layer_base,
                self.plane_slice(),
            ),
            layer_count: self.attached_layer_count(texture.array_layer_count()),
            layer_stride: texture.mip_level_count,
            plane_stride: texture.mip_level_count * texture.array_layer_count(),
        })
    }

    pub(crate) unsafe fn to_srv(&self) -> Option<Direct3D12::D3D12_SHADER_RESOURCE_VIEW_DESC> {
        let swizzle = if self.aspects == crate::FormatAspects::STENCIL {
            // Stencil views use `DXGI_FORMAT_X24_TYPELESS_G8_UINT` or
            // `DXGI_FORMAT_X32_TYPELESS_G8X24_UINT`, which have the stencil value in
            // the green component. WebGPU specifies that the stencil value be in the
            // red component. It also specifies that the remaining components _should_
            // be (0, 0, 1), but may have an unspecified value.
            wgt::TextureComponentSwizzle {
                r: wgt::ComponentSwizzle::G,
                g: wgt::ComponentSwizzle::Zero,
                b: wgt::ComponentSwizzle::Zero,
                a: wgt::ComponentSwizzle::One,
            }
            .compose(self.swizzle)
        } else {
            self.swizzle
        };

        let mut desc = Direct3D12::D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: self.srv_uav_format?,
            ViewDimension: Direct3D12::D3D12_SRV_DIMENSION_UNKNOWN,
            Shader4ComponentMapping: crate::dx12::conv::map_texture_component_swizzle(swizzle).0
                as u32,
            Anonymous: Default::default(),
        };

        match self.dimension {
            wgt::TextureViewDimension::D1 => {
                desc.ViewDimension = Direct3D12::D3D12_SRV_DIMENSION_TEXTURE1D;
                desc.Anonymous.Texture1D = Direct3D12::D3D12_TEX1D_SRV {
                    MostDetailedMip: self.mip_level_base,
                    MipLevels: self.mip_level_count,
                    ResourceMinLODClamp: 0.0,
                }
            }
            /*
            wgt::TextureViewDimension::D1Array => {
                desc.ViewDimension = Direct3D12::D3D12_SRV_DIMENSION_TEXTURE1DARRAY;
                desc.Anonymous.Texture1DArray = Direct3D12::D3D12_TEX1D_ARRAY_SRV {
                    MostDetailedMip: self.mip_level_base,
                    MipLevels: self.mip_level_count,
                    FirstArraySlice: self.array_layer_base,
                    ArraySize: self.array_layer_count,
                    ResourceMinLODClamp: 0.0,
                }
            }
            */
            wgt::TextureViewDimension::D2 if self.multisampled && self.array_layer_base == 0 => {
                desc.ViewDimension = Direct3D12::D3D12_SRV_DIMENSION_TEXTURE2DMS;
                desc.Anonymous.Texture2DMS = Direct3D12::D3D12_TEX2DMS_SRV {
                    UnusedField_NothingToDefine: 0,
                }
            }
            wgt::TextureViewDimension::D2 if self.array_layer_base == 0 => {
                desc.ViewDimension = Direct3D12::D3D12_SRV_DIMENSION_TEXTURE2D;
                desc.Anonymous.Texture2D = Direct3D12::D3D12_TEX2D_SRV {
                    MostDetailedMip: self.mip_level_base,
                    MipLevels: self.mip_level_count,
                    PlaneSlice: self.plane_slice(),
                    ResourceMinLODClamp: 0.0,
                }
            }
            wgt::TextureViewDimension::D2 | wgt::TextureViewDimension::D2Array
                if self.multisampled =>
            {
                desc.ViewDimension = Direct3D12::D3D12_SRV_DIMENSION_TEXTURE2DMSARRAY;
                desc.Anonymous.Texture2DMSArray = Direct3D12::D3D12_TEX2DMS_ARRAY_SRV {
                    FirstArraySlice: self.array_layer_base,
                    ArraySize: self.array_layer_count,
                }
            }
            wgt::TextureViewDimension::D2 | wgt::TextureViewDimension::D2Array => {
                desc.ViewDimension = Direct3D12::D3D12_SRV_DIMENSION_TEXTURE2DARRAY;
                desc.Anonymous.Texture2DArray = Direct3D12::D3D12_TEX2D_ARRAY_SRV {
                    MostDetailedMip: self.mip_level_base,
                    MipLevels: self.mip_level_count,
                    FirstArraySlice: self.array_layer_base,
                    ArraySize: self.array_layer_count,
                    PlaneSlice: self.plane_slice(),
                    ResourceMinLODClamp: 0.0,
                }
            }
            wgt::TextureViewDimension::D3 => {
                desc.ViewDimension = Direct3D12::D3D12_SRV_DIMENSION_TEXTURE3D;
                desc.Anonymous.Texture3D = Direct3D12::D3D12_TEX3D_SRV {
                    MostDetailedMip: self.mip_level_base,
                    MipLevels: self.mip_level_count,
                    ResourceMinLODClamp: 0.0,
                }
            }
            wgt::TextureViewDimension::Cube if self.array_layer_base == 0 => {
                desc.ViewDimension = Direct3D12::D3D12_SRV_DIMENSION_TEXTURECUBE;
                desc.Anonymous.TextureCube = Direct3D12::D3D12_TEXCUBE_SRV {
                    MostDetailedMip: self.mip_level_base,
                    MipLevels: self.mip_level_count,
                    ResourceMinLODClamp: 0.0,
                }
            }
            wgt::TextureViewDimension::Cube | wgt::TextureViewDimension::CubeArray => {
                desc.ViewDimension = Direct3D12::D3D12_SRV_DIMENSION_TEXTURECUBEARRAY;
                desc.Anonymous.TextureCubeArray = Direct3D12::D3D12_TEXCUBE_ARRAY_SRV {
                    MostDetailedMip: self.mip_level_base,
                    MipLevels: self.mip_level_count,
                    First2DArrayFace: self.array_layer_base,
                    NumCubes: if self.array_layer_count == !0 {
                        !0
                    } else {
                        self.array_layer_count / 6
                    },
                    ResourceMinLODClamp: 0.0,
                }
            }
        }

        Some(desc)
    }

    pub(crate) unsafe fn to_uav(&self) -> Option<Direct3D12::D3D12_UNORDERED_ACCESS_VIEW_DESC> {
        let mut desc = Direct3D12::D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: self.srv_uav_format?,
            ViewDimension: Direct3D12::D3D12_UAV_DIMENSION_UNKNOWN,
            Anonymous: Default::default(),
        };

        match self.dimension {
            wgt::TextureViewDimension::D1 => {
                desc.ViewDimension = Direct3D12::D3D12_UAV_DIMENSION_TEXTURE1D;
                desc.Anonymous.Texture1D = Direct3D12::D3D12_TEX1D_UAV {
                    MipSlice: self.mip_level_base,
                }
            }
            /*
            wgt::TextureViewDimension::D1Array => {
                desc.ViewDimension = Direct3D12::D3D12_UAV_DIMENSION_TEXTURE1DARRAY;
                desc.Anonymous.Texture1DArray = Direct3D12::D3D12_TEX1D_ARRAY_UAV {
                    MipSlice: self.mip_level_base,
                    FirstArraySlice: self.array_layer_base,
                    ArraySize,
                }
            }*/
            wgt::TextureViewDimension::D2 if self.array_layer_base == 0 => {
                desc.ViewDimension = Direct3D12::D3D12_UAV_DIMENSION_TEXTURE2D;
                desc.Anonymous.Texture2D = Direct3D12::D3D12_TEX2D_UAV {
                    MipSlice: self.mip_level_base,
                    PlaneSlice: self.plane_slice(),
                }
            }
            wgt::TextureViewDimension::D2 | wgt::TextureViewDimension::D2Array => {
                desc.ViewDimension = Direct3D12::D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
                desc.Anonymous.Texture2DArray = Direct3D12::D3D12_TEX2D_ARRAY_UAV {
                    MipSlice: self.mip_level_base,
                    FirstArraySlice: self.array_layer_base,
                    ArraySize: self.array_layer_count,
                    PlaneSlice: self.plane_slice(),
                }
            }
            wgt::TextureViewDimension::D3 => {
                desc.ViewDimension = Direct3D12::D3D12_UAV_DIMENSION_TEXTURE3D;
                desc.Anonymous.Texture3D = Direct3D12::D3D12_TEX3D_UAV {
                    MipSlice: self.mip_level_base,
                    FirstWSlice: 0,
                    WSize: u32::MAX,
                }
            }
            wgt::TextureViewDimension::Cube | wgt::TextureViewDimension::CubeArray => {
                panic!("Unable to view texture as cube UAV")
            }
        }

        Some(desc)
    }

    pub(crate) unsafe fn to_rtv(&self) -> Direct3D12::D3D12_RENDER_TARGET_VIEW_DESC {
        let mut desc = Direct3D12::D3D12_RENDER_TARGET_VIEW_DESC {
            Format: self.rtv_dsv_format,
            ViewDimension: Direct3D12::D3D12_RTV_DIMENSION_UNKNOWN,
            Anonymous: Default::default(),
        };

        match self.dimension {
            wgt::TextureViewDimension::D1 => {
                desc.ViewDimension = Direct3D12::D3D12_RTV_DIMENSION_TEXTURE1D;
                desc.Anonymous.Texture1D = Direct3D12::D3D12_TEX1D_RTV {
                    MipSlice: self.mip_level_base,
                }
            }
            /*
            wgt::TextureViewDimension::D1Array => {
                desc.ViewDimension = Direct3D12::D3D12_RTV_DIMENSION_TEXTURE1DARRAY;
                desc.Anonymous.Texture1DArray = Direct3D12::D3D12_TEX1D_ARRAY_RTV {
                    MipSlice: self.mip_level_base,
                    FirstArraySlice: self.array_layer_base,
                    ArraySize,
                }
            }*/
            wgt::TextureViewDimension::D2 if self.multisampled && self.array_layer_base == 0 => {
                desc.ViewDimension = Direct3D12::D3D12_RTV_DIMENSION_TEXTURE2DMS;
                desc.Anonymous.Texture2DMS = Direct3D12::D3D12_TEX2DMS_RTV {
                    UnusedField_NothingToDefine: 0,
                }
            }
            wgt::TextureViewDimension::D2 if self.array_layer_base == 0 => {
                desc.ViewDimension = Direct3D12::D3D12_RTV_DIMENSION_TEXTURE2D;
                desc.Anonymous.Texture2D = Direct3D12::D3D12_TEX2D_RTV {
                    MipSlice: self.mip_level_base,
                    PlaneSlice: self.plane_slice(),
                }
            }
            wgt::TextureViewDimension::D2 | wgt::TextureViewDimension::D2Array
                if self.multisampled =>
            {
                desc.ViewDimension = Direct3D12::D3D12_RTV_DIMENSION_TEXTURE2DMSARRAY;
                desc.Anonymous.Texture2DMSArray = Direct3D12::D3D12_TEX2DMS_ARRAY_RTV {
                    FirstArraySlice: self.array_layer_base,
                    ArraySize: self.array_layer_count,
                }
            }
            wgt::TextureViewDimension::D2 | wgt::TextureViewDimension::D2Array => {
                desc.ViewDimension = Direct3D12::D3D12_RTV_DIMENSION_TEXTURE2DARRAY;
                desc.Anonymous.Texture2DArray = Direct3D12::D3D12_TEX2D_ARRAY_RTV {
                    MipSlice: self.mip_level_base,
                    FirstArraySlice: self.array_layer_base,
                    ArraySize: self.array_layer_count,
                    PlaneSlice: self.plane_slice(),
                }
            }
            wgt::TextureViewDimension::D3
            | wgt::TextureViewDimension::Cube
            | wgt::TextureViewDimension::CubeArray => {
                panic!("Unable to view texture as cube or 3D RTV")
            }
        }

        desc
    }

    pub(crate) unsafe fn to_dsv(
        &self,
        depth_read_only: bool,
        stencil_read_only: bool,
    ) -> Direct3D12::D3D12_DEPTH_STENCIL_VIEW_DESC {
        let mut desc = Direct3D12::D3D12_DEPTH_STENCIL_VIEW_DESC {
            Format: self.rtv_dsv_format,
            ViewDimension: Direct3D12::D3D12_DSV_DIMENSION_UNKNOWN,
            Flags: {
                let mut flags = Direct3D12::D3D12_DSV_FLAG_NONE;
                if depth_read_only && self.aspects.contains(crate::FormatAspects::DEPTH) {
                    flags |= Direct3D12::D3D12_DSV_FLAG_READ_ONLY_DEPTH;
                }
                if stencil_read_only && self.aspects.contains(crate::FormatAspects::STENCIL) {
                    flags |= Direct3D12::D3D12_DSV_FLAG_READ_ONLY_STENCIL;
                }
                flags
            },
            Anonymous: Default::default(),
        };

        match self.dimension {
            wgt::TextureViewDimension::D1 => {
                desc.ViewDimension = Direct3D12::D3D12_DSV_DIMENSION_TEXTURE1D;
                desc.Anonymous.Texture1D = Direct3D12::D3D12_TEX1D_DSV {
                    MipSlice: self.mip_level_base,
                }
            }
            /*
            wgt::TextureViewDimension::D1Array => {
                desc.ViewDimension = Direct3D12::D3D12_DSV_DIMENSION_TEXTURE1DARRAY;
                desc.Anonymous.Texture1DArray = Direct3D12::D3D12_TEX1D_ARRAY_DSV {
                    MipSlice: self.mip_level_base,
                    FirstArraySlice: self.array_layer_base,
                    ArraySize,
                }
            }*/
            wgt::TextureViewDimension::D2 if self.multisampled && self.array_layer_base == 0 => {
                desc.ViewDimension = Direct3D12::D3D12_DSV_DIMENSION_TEXTURE2DMS;
                desc.Anonymous.Texture2DMS = Direct3D12::D3D12_TEX2DMS_DSV {
                    UnusedField_NothingToDefine: 0,
                }
            }
            wgt::TextureViewDimension::D2 if self.array_layer_base == 0 => {
                desc.ViewDimension = Direct3D12::D3D12_DSV_DIMENSION_TEXTURE2D;

                desc.Anonymous.Texture2D = Direct3D12::D3D12_TEX2D_DSV {
                    MipSlice: self.mip_level_base,
                }
            }
            wgt::TextureViewDimension::D2 | wgt::TextureViewDimension::D2Array
                if self.multisampled =>
            {
                desc.ViewDimension = Direct3D12::D3D12_DSV_DIMENSION_TEXTURE2DMSARRAY;
                desc.Anonymous.Texture2DMSArray = Direct3D12::D3D12_TEX2DMS_ARRAY_DSV {
                    FirstArraySlice: self.array_layer_base,
                    ArraySize: self.array_layer_count,
                }
            }
            wgt::TextureViewDimension::D2 | wgt::TextureViewDimension::D2Array => {
                desc.ViewDimension = Direct3D12::D3D12_DSV_DIMENSION_TEXTURE2DARRAY;
                desc.Anonymous.Texture2DArray = Direct3D12::D3D12_TEX2D_ARRAY_DSV {
                    MipSlice: self.mip_level_base,
                    FirstArraySlice: self.array_layer_base,
                    ArraySize: self.array_layer_count,
                }
            }
            wgt::TextureViewDimension::D3
            | wgt::TextureViewDimension::Cube
            | wgt::TextureViewDimension::CubeArray => {
                panic!("Unable to view texture as cube or 3D DSV")
            }
        }

        desc
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;
    use crate::FormatAspects as Fa;
    use wgt::TextureUses as Tu;

    /// Mip 1 of layers 2 and 3, in the first plane of a texture with 3 mips and 5 layers.
    const ATTACHED: AttachedSubresources = AttachedSubresources {
        first: 1 + 2 * 3,
        layer_count: 2,
        layer_stride: 3,
        plane_stride: 3 * 5,
    };

    fn subresources(attached: impl IntoIterator<Item = AttachedSubresources>) -> Vec<u32> {
        attached
            .into_iter()
            .flat_map(AttachedSubresources::regions)
            .inspect(|region| {
                assert_eq!(region.NumSubresources, 1);
                assert_eq!(region.NumRects, 0);
                assert!(region.pRects.is_null());
            })
            .map(|region| region.FirstSubresource)
            .collect()
    }

    #[test]
    fn discard_covers_only_the_attached_mip_of_each_layer() {
        assert_eq!(subresources([ATTACHED]), [7, 10]);
    }

    #[test]
    fn only_array_views_attach_several_layers() {
        let attached = |dimension, array_layer_count| {
            ViewDescriptor {
                dimension,
                aspects: Fa::COLOR,
                rtv_dsv_format: Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
                srv_uav_format: None,
                multisampled: false,
                array_layer_base: 2,
                array_layer_count,
                mip_level_base: 0,
                mip_level_count: 1,
                swizzle: Default::default(),
                plane_slice_override: None,
            }
            .attached_layer_count(5)
        };
        assert_eq!(attached(wgt::TextureViewDimension::D2, !0), 1);
        assert_eq!(attached(wgt::TextureViewDimension::D2, 2), 1);
        assert_eq!(attached(wgt::TextureViewDimension::D2Array, 2), 2);
        assert_eq!(attached(wgt::TextureViewDimension::D2Array, !0), 3);
    }

    #[test]
    fn discard_selects_depth_and_stencil_planes() {
        let planes = |depth, stencil| {
            subresources(ATTACHED.depth_stencil_planes(
                Fa::DEPTH_STENCIL,
                Tu::DEPTH_WRITE | Tu::STENCIL_WRITE,
                depth,
                stencil,
            ))
        };
        assert_eq!(planes(true, true), [7, 10, 22, 25]);
        assert_eq!(planes(true, false), [7, 10]);
        assert_eq!(planes(false, true), [22, 25]);
        assert!(planes(false, false).is_empty());
    }

    #[test]
    fn discard_skips_read_only_planes() {
        let planes = |usage| {
            subresources(ATTACHED.depth_stencil_planes(Fa::DEPTH_STENCIL, usage, true, true))
        };
        assert_eq!(planes(Tu::DEPTH_WRITE | Tu::STENCIL_READ), [7, 10]);
        assert_eq!(planes(Tu::DEPTH_READ | Tu::STENCIL_WRITE), [22, 25]);
        assert!(planes(Tu::DEPTH_READ | Tu::STENCIL_READ | Tu::RESOURCE).is_empty());
    }

    #[test]
    fn discard_uses_the_plane_of_a_single_aspect_view() {
        let usage = Tu::DEPTH_WRITE | Tu::STENCIL_WRITE;
        let stencil_view = AttachedSubresources {
            first: ATTACHED.first + ATTACHED.plane_stride,
            ..ATTACHED
        };
        assert_eq!(
            subresources(stencil_view.depth_stencil_planes(Fa::STENCIL, usage, true, true)),
            [22, 25]
        );
        assert_eq!(
            subresources(ATTACHED.depth_stencil_planes(Fa::DEPTH, usage, true, true)),
            [7, 10]
        );
    }
}
