# Godot 4.6 rendering API coverage index

This is the source index for the [Fresco-3D implementation backlog](fresco-3d-godot-features.md). The entries are upstream identifiers grouped by the item that owns their semantics. They are a checklist for implementation and later Godot upgrades. Several setters can share one retained record, and many getters can be answered from the producer's accepted state. A listing here is a proposed routing decision.

| Pinned inventory | Members checked |
|---|---:|
| [RenderingServer](https://github.com/godotengine/godot/blob/89cea143987d564363e15d207438530651d943ac/doc/classes/RenderingServer.xml) methods | 524 |
| [BaseMaterial3D](https://github.com/godotengine/godot/blob/89cea143987d564363e15d207438530651d943ac/doc/classes/BaseMaterial3D.xml) declared properties | 131 |
| [Environment](https://github.com/godotengine/godot/blob/89cea143987d564363e15d207438530651d943ac/doc/classes/Environment.xml) declared properties | 100 |
| [GeometryInstance3D](https://github.com/godotengine/godot/blob/89cea143987d564363e15d207438530651d943ac/doc/classes/GeometryInstance3D.xml) declared properties | 16 |
| [Camera3D](https://github.com/godotengine/godot/blob/89cea143987d564363e15d207438530651d943ac/doc/classes/Camera3D.xml) declared properties | 15 |
| [Viewport](https://github.com/godotengine/godot/blob/89cea143987d564363e15d207438530651d943ac/doc/classes/Viewport.xml) declared properties | 51 |

Each identifier occurs once within its inventory. “2D” denotes the separate canvas path. “Producer” covers engine-local state, authoring, input, or utility calls. A joint entry has more than one owning item. The index covers the public declarations at commit `89cea14398`. Values selected by enums, renderer-internal implementation and features exposed through other classes are handled in the main backlog, including skeletons, particle process materials, GI resources, compositor shaders and XR. Audit new or removed identifiers and changed enum values when upgrading the pin.

## RenderingServer

| Backlog item | Methods |
|---|---|
| G01 | `free_rid`, `has_feature`, `has_os_feature` |
| G02/G04 | `mesh_surface_update_attribute_region`, `mesh_surface_update_index_region`, `mesh_surface_update_vertex_region` |
| G03 | `instance_set_scenario`, `scenario_create`, `viewport_set_scenario` |
| G04 | `mesh_add_surface`, `mesh_add_surface_from_arrays`, `mesh_clear`, `mesh_create`, `mesh_create_from_surfaces`, `mesh_get_surface`, `mesh_get_surface_count`, `mesh_surface_get_arrays` |
| G04 | `mesh_surface_get_format_attribute_stride`, `mesh_surface_get_format_index_stride`, `mesh_surface_get_format_normal_tangent_stride`, `mesh_surface_get_format_offset`, `mesh_surface_get_format_vertex_stride`, `mesh_surface_get_material`, `mesh_surface_remove`, `mesh_surface_set_material` |
| G05 | `instance_create`, `instance_create2`, `instance_geometry_set_material_override`, `instance_set_base`, `instance_set_surface_override_material`, `instance_set_transform` |
| G05/G07/G22 | `instance_geometry_set_flag` |
| G06 | `camera_create`, `camera_set_cull_mask`, `camera_set_frustum`, `camera_set_orthogonal`, `camera_set_perspective`, `camera_set_transform`, `camera_set_use_vertical_aspect`, `viewport_attach_camera` |
| G07 | `instance_geometry_set_lod_bias`, `instance_geometry_set_visibility_range`, `instance_set_custom_aabb`, `instance_set_extra_visibility_margin`, `instance_set_ignore_culling`, `instance_set_layer_mask`, `instance_set_visibility_parent`, `instance_set_visible` |
| G07 | `mesh_get_custom_aabb`, `mesh_set_custom_aabb`, `occluder_create`, `occluder_set_mesh`, `viewport_set_occlusion_culling_build_quality`, `viewport_set_occlusion_rays_per_thread`, `viewport_set_use_occlusion_culling` |
| G08 | `multimesh_allocate_data`, `multimesh_create`, `multimesh_get_aabb`, `multimesh_get_buffer`, `multimesh_get_custom_aabb`, `multimesh_get_instance_count`, `multimesh_get_mesh`, `multimesh_get_visible_instances` |
| G08 | `multimesh_instance_get_color`, `multimesh_instance_get_custom_data`, `multimesh_instance_get_transform`, `multimesh_instance_reset_physics_interpolation`, `multimesh_instance_set_color`, `multimesh_instance_set_custom_data`, `multimesh_instance_set_transform`, `multimesh_instances_reset_physics_interpolation` |
| G08 | `multimesh_set_buffer`, `multimesh_set_custom_aabb`, `multimesh_set_mesh`, `multimesh_set_physics_interpolated`, `multimesh_set_physics_interpolation_quality`, `multimesh_set_visible_instances` |
| G08/G31 | `multimesh_set_buffer_interpolated` |
| G09 | `texture_2d_create`, `texture_2d_layered_create`, `texture_2d_layered_placeholder_create`, `texture_2d_placeholder_create`, `texture_2d_update`, `texture_3d_create`, `texture_3d_placeholder_create`, `texture_3d_update` |
| G09 | `texture_get_format`, `texture_proxy_create`, `texture_proxy_update`, `texture_replace`, `texture_set_force_redraw_if_visible`, `texture_set_size_override`, `viewport_set_anisotropic_filtering_level`, `viewport_set_texture_mipmap_bias` |
| G09/G36 | `texture_2d_get`, `texture_2d_layer_get`, `texture_3d_get` |
| G11 | `sub_surface_scattering_set_quality`, `sub_surface_scattering_set_scale` |
| G12 | `instance_geometry_set_material_overlay`, `instance_geometry_set_transparency`, `instance_set_pivot_data`, `material_set_next_pass`, `material_set_render_priority` |
| G13 | `directional_light_create`, `light_projectors_set_filter`, `light_set_bake_mode`, `light_set_color`, `light_set_cull_mask`, `light_set_distance_fade`, `light_set_negative`, `light_set_param` |
| G13 | `light_set_projector`, `omni_light_create`, `spot_light_create` |
| G13/G15 | `light_directional_set_sky_mode` |
| G14 | `directional_shadow_atlas_set_size`, `directional_soft_shadow_filter_set_quality`, `instance_geometry_set_cast_shadows_setting`, `light_directional_set_blend_splits`, `light_directional_set_shadow_mode`, `light_omni_set_shadow_mode`, `light_set_reverse_cull_face_mode`, `light_set_shadow` |
| G14 | `light_set_shadow_caster_mask`, `mesh_set_shadow_mesh`, `positional_soft_shadow_filter_set_quality`, `viewport_set_positional_shadow_atlas_quadrant_subdivision`, `viewport_set_positional_shadow_atlas_size` |
| G15 | `camera_set_environment`, `environment_create`, `environment_set_ambient_light`, `environment_set_bg_color`, `environment_set_bg_energy`, `environment_set_sky`, `environment_set_sky_custom_fov`, `environment_set_sky_orientation` |
| G15 | `get_default_clear_color`, `scenario_set_environment`, `scenario_set_fallback_environment`, `set_default_clear_color`, `sky_create`, `sky_set_material`, `sky_set_mode`, `sky_set_radiance_size` |
| G15 | `viewport_set_environment_mode` |
| G15/G32/G33 | `environment_set_background` |
| G15/G36 | `environment_bake_panorama`, `sky_bake_panorama` |
| G16 | `instance_attach_skeleton`, `mesh_surface_get_format_skin_stride`, `mesh_surface_update_skin_region`, `skeleton_allocate_data`, `skeleton_bone_get_transform`, `skeleton_bone_set_transform`, `skeleton_create`, `skeleton_get_bone_count` |
| G17 | `instance_set_blend_shape_weight`, `mesh_get_blend_shape_count`, `mesh_get_blend_shape_mode`, `mesh_set_blend_shape_mode`, `mesh_surface_get_blend_shape_arrays` |
| G18 | `particles_create`, `particles_emit`, `particles_get_current_aabb`, `particles_get_emitting`, `particles_is_inactive`, `particles_request_process`, `particles_request_process_time`, `particles_restart` |
| G18 | `particles_set_amount`, `particles_set_amount_ratio`, `particles_set_collision_base_size`, `particles_set_custom_aabb`, `particles_set_draw_order`, `particles_set_draw_pass_mesh`, `particles_set_draw_passes`, `particles_set_emission_transform` |
| G18 | `particles_set_emitter_velocity`, `particles_set_emitting`, `particles_set_explosiveness_ratio`, `particles_set_fixed_fps`, `particles_set_fractional_delta`, `particles_set_interp_to_end`, `particles_set_interpolate`, `particles_set_lifetime` |
| G18 | `particles_set_mode`, `particles_set_one_shot`, `particles_set_pre_process_time`, `particles_set_process_material`, `particles_set_randomness_ratio`, `particles_set_speed_scale`, `particles_set_subemitter`, `particles_set_trail_bind_poses` |
| G18 | `particles_set_trails`, `particles_set_transform_align`, `particles_set_use_local_coordinates` |
| G19 | `particles_collision_create`, `particles_collision_height_field_update`, `particles_collision_set_attractor_attenuation`, `particles_collision_set_attractor_directionality`, `particles_collision_set_attractor_strength`, `particles_collision_set_box_extents`, `particles_collision_set_collision_type`, `particles_collision_set_cull_mask` |
| G19 | `particles_collision_set_field_texture`, `particles_collision_set_height_field_mask`, `particles_collision_set_height_field_resolution`, `particles_collision_set_sphere_radius` |
| G20 | `decal_create`, `decal_set_albedo_mix`, `decal_set_cull_mask`, `decal_set_distance_fade`, `decal_set_emission_energy`, `decal_set_fade`, `decal_set_modulate`, `decal_set_normal_fade` |
| G20 | `decal_set_size`, `decal_set_texture`, `decals_set_filter` |
| G21 | `reflection_probe_create`, `reflection_probe_set_ambient_color`, `reflection_probe_set_ambient_energy`, `reflection_probe_set_ambient_mode`, `reflection_probe_set_as_interior`, `reflection_probe_set_blend_distance`, `reflection_probe_set_cull_mask`, `reflection_probe_set_enable_box_projection` |
| G21 | `reflection_probe_set_enable_shadows`, `reflection_probe_set_intensity`, `reflection_probe_set_max_distance`, `reflection_probe_set_mesh_lod_threshold`, `reflection_probe_set_origin_offset`, `reflection_probe_set_reflection_mask`, `reflection_probe_set_resolution`, `reflection_probe_set_size` |
| G21 | `reflection_probe_set_update_mode` |
| G22 | `instance_geometry_set_lightmap`, `lightmap_create`, `lightmap_get_probe_capture_bsp_tree`, `lightmap_get_probe_capture_points`, `lightmap_get_probe_capture_sh`, `lightmap_get_probe_capture_tetrahedra`, `lightmap_set_baked_exposure_normalization`, `lightmap_set_probe_bounds` |
| G22 | `lightmap_set_probe_capture_data`, `lightmap_set_probe_capture_update_speed`, `lightmap_set_probe_interior`, `lightmap_set_textures`, `lightmaps_set_bicubic_filter` |
| G23 | `voxel_gi_allocate_data`, `voxel_gi_create`, `voxel_gi_get_data_cells`, `voxel_gi_get_distance_field`, `voxel_gi_get_level_counts`, `voxel_gi_get_octree_cells`, `voxel_gi_get_octree_size`, `voxel_gi_get_to_cell_xform` |
| G23 | `voxel_gi_set_baked_exposure_normalization`, `voxel_gi_set_bias`, `voxel_gi_set_dynamic_range`, `voxel_gi_set_energy`, `voxel_gi_set_interior`, `voxel_gi_set_normal_bias`, `voxel_gi_set_propagation`, `voxel_gi_set_quality` |
| G23 | `voxel_gi_set_use_two_bounces` |
| G23/G24 | `gi_set_use_half_resolution` |
| G24 | `environment_set_sdfgi`, `environment_set_sdfgi_frames_to_converge`, `environment_set_sdfgi_frames_to_update_light`, `environment_set_sdfgi_ray_count`, `light_set_max_sdfgi_cascade` |
| G25 | `environment_set_fog`, `environment_set_fog_depth` |
| G26 | `environment_set_volumetric_fog`, `environment_set_volumetric_fog_filter_active`, `environment_set_volumetric_fog_volume_size`, `fog_volume_create`, `fog_volume_set_material`, `fog_volume_set_shape`, `fog_volume_set_size` |
| G28 | `environment_set_ssao`, `environment_set_ssao_quality`, `environment_set_ssil_quality`, `environment_set_ssr`, `environment_set_ssr_half_size`, `environment_set_ssr_roughness_quality` |
| G29 | `camera_attributes_create`, `camera_attributes_set_auto_exposure`, `camera_attributes_set_dof_blur`, `camera_attributes_set_dof_blur_bokeh_shape`, `camera_attributes_set_dof_blur_quality`, `camera_attributes_set_exposure`, `camera_set_camera_attributes`, `environment_glow_set_use_bicubic_upscale` |
| G29 | `environment_set_adjustment`, `environment_set_glow`, `environment_set_tonemap`, `environment_set_tonemap_agx_contrast`, `material_set_use_debanding`, `scenario_set_camera_attributes`, `viewport_set_use_debanding` |
| G30 | `screen_space_roughness_limiter_set_active`, `viewport_set_fsr_sharpness`, `viewport_set_msaa_3d`, `viewport_set_scaling_3d_scale`, `viewport_set_screen_space_aa`, `viewport_set_vrs_texture`, `viewport_set_vrs_update_mode` |
| G30/G31 | `viewport_set_scaling_3d_mode` |
| G30/G37 | `viewport_set_vrs_mode` |
| G31 | `instance_teleport`, `viewport_set_use_taa` |
| G32 | `viewport_create`, `viewport_get_update_mode`, `viewport_set_active`, `viewport_set_clear_mode`, `viewport_set_disable_3d`, `viewport_set_parent_viewport`, `viewport_set_size`, `viewport_set_update_mode` |
| G32/G36 | `viewport_get_render_target`, `viewport_get_texture` |
| G33 | `environment_set_canvas_max_layer`, `viewport_attach_to_screen`, `viewport_set_render_direct_to_screen`, `viewport_set_transparent_background`, `viewport_set_use_hdr_2d` |
| G34 | `get_shader_parameter_list`, `global_shader_parameter_add`, `global_shader_parameter_get`, `global_shader_parameter_get_list`, `global_shader_parameter_get_type`, `global_shader_parameter_remove`, `global_shader_parameter_set`, `global_shader_parameter_set_override` |
| G34 | `instance_geometry_get_shader_parameter`, `instance_geometry_get_shader_parameter_default_value`, `instance_geometry_get_shader_parameter_list`, `instance_geometry_set_shader_parameter`, `material_create`, `material_get_param`, `material_set_param`, `material_set_shader` |
| G34 | `shader_create`, `shader_get_code`, `shader_get_default_texture_parameter`, `shader_get_parameter_default`, `shader_set_code`, `shader_set_default_texture_parameter` |
| G35 | `camera_set_compositor`, `compositor_create`, `compositor_effect_create`, `compositor_effect_set_callback`, `compositor_effect_set_enabled`, `compositor_effect_set_flag`, `compositor_set_compositor_effects`, `scenario_set_compositor` |
| G36 | `call_on_render_thread`, `create_local_rendering_device`, `environment_set_camera_id`, `get_rendering_device`, `is_on_render_thread`, `multimesh_get_buffer_rd_rid`, `multimesh_get_command_buffer_rd_rid`, `texture_create_from_native_handle` |
| G36 | `texture_get_native_handle`, `texture_get_rd_texture`, `texture_rd_create` |
| G37 | `viewport_set_use_xr` |
| G38 | `instances_cull_aabb`, `instances_cull_convex`, `instances_cull_ray`, `visibility_notifier_create`, `visibility_notifier_set_aabb`, `visibility_notifier_set_callbacks` |
| G39 | `force_draw`, `force_sync`, `get_current_rendering_driver_name`, `get_current_rendering_method`, `get_frame_setup_time_cpu`, `get_rendering_info`, `get_video_adapter_api_version`, `get_video_adapter_name` |
| G39 | `get_video_adapter_type`, `get_video_adapter_vendor`, `has_changed`, `request_frame_drawn_callback`, `set_debug_generate_wireframes`, `viewport_get_measured_render_time_cpu`, `viewport_get_measured_render_time_gpu`, `viewport_get_render_info` |
| G39 | `viewport_set_debug_draw`, `viewport_set_measure_render_time` |
| 2D | `canvas_create`, `canvas_item_add_animation_slice`, `canvas_item_add_circle`, `canvas_item_add_clip_ignore`, `canvas_item_add_ellipse`, `canvas_item_add_lcd_texture_rect_region`, `canvas_item_add_line`, `canvas_item_add_mesh` |
| 2D | `canvas_item_add_msdf_texture_rect_region`, `canvas_item_add_multiline`, `canvas_item_add_multimesh`, `canvas_item_add_nine_patch`, `canvas_item_add_particles`, `canvas_item_add_polygon`, `canvas_item_add_polyline`, `canvas_item_add_primitive` |
| 2D | `canvas_item_add_rect`, `canvas_item_add_set_transform`, `canvas_item_add_texture_rect`, `canvas_item_add_texture_rect_region`, `canvas_item_add_triangle_array`, `canvas_item_attach_skeleton`, `canvas_item_clear`, `canvas_item_create` |
| 2D | `canvas_item_get_instance_shader_parameter`, `canvas_item_get_instance_shader_parameter_default_value`, `canvas_item_get_instance_shader_parameter_list`, `canvas_item_reset_physics_interpolation`, `canvas_item_set_canvas_group_mode`, `canvas_item_set_clip`, `canvas_item_set_copy_to_backbuffer`, `canvas_item_set_custom_rect` |
| 2D | `canvas_item_set_default_texture_filter`, `canvas_item_set_default_texture_repeat`, `canvas_item_set_distance_field_mode`, `canvas_item_set_draw_behind_parent`, `canvas_item_set_draw_index`, `canvas_item_set_instance_shader_parameter`, `canvas_item_set_interpolated`, `canvas_item_set_light_mask` |
| 2D | `canvas_item_set_material`, `canvas_item_set_modulate`, `canvas_item_set_parent`, `canvas_item_set_self_modulate`, `canvas_item_set_sort_children_by_y`, `canvas_item_set_transform`, `canvas_item_set_use_parent_material`, `canvas_item_set_visibility_layer` |
| 2D | `canvas_item_set_visibility_notifier`, `canvas_item_set_visible`, `canvas_item_set_z_as_relative_to_parent`, `canvas_item_set_z_index`, `canvas_item_transform_physics_interpolation`, `canvas_light_attach_to_canvas`, `canvas_light_create`, `canvas_light_occluder_attach_to_canvas` |
| 2D | `canvas_light_occluder_create`, `canvas_light_occluder_reset_physics_interpolation`, `canvas_light_occluder_set_as_sdf_collision`, `canvas_light_occluder_set_enabled`, `canvas_light_occluder_set_interpolated`, `canvas_light_occluder_set_light_mask`, `canvas_light_occluder_set_polygon`, `canvas_light_occluder_set_transform` |
| 2D | `canvas_light_occluder_transform_physics_interpolation`, `canvas_light_reset_physics_interpolation`, `canvas_light_set_blend_mode`, `canvas_light_set_color`, `canvas_light_set_enabled`, `canvas_light_set_energy`, `canvas_light_set_height`, `canvas_light_set_interpolated` |
| 2D | `canvas_light_set_item_cull_mask`, `canvas_light_set_item_shadow_cull_mask`, `canvas_light_set_layer_range`, `canvas_light_set_mode`, `canvas_light_set_shadow_color`, `canvas_light_set_shadow_enabled`, `canvas_light_set_shadow_filter`, `canvas_light_set_shadow_smooth` |
| 2D | `canvas_light_set_texture`, `canvas_light_set_texture_offset`, `canvas_light_set_texture_scale`, `canvas_light_set_transform`, `canvas_light_set_z_range`, `canvas_light_transform_physics_interpolation`, `canvas_occluder_polygon_create`, `canvas_occluder_polygon_set_cull_mode` |
| 2D | `canvas_occluder_polygon_set_shape`, `canvas_set_disable_scale`, `canvas_set_item_mirroring`, `canvas_set_item_repeat`, `canvas_set_modulate`, `canvas_set_shadow_texture_size`, `canvas_texture_create`, `canvas_texture_set_channel` |
| 2D | `canvas_texture_set_shading_parameters`, `canvas_texture_set_texture_filter`, `canvas_texture_set_texture_repeat`, `debug_canvas_item_get_rect`, `multimesh_instance_get_transform_2d`, `multimesh_instance_set_transform_2d`, `skeleton_bone_get_transform_2d`, `skeleton_bone_set_transform_2d` |
| 2D | `skeleton_set_base_transform_2d`, `viewport_attach_canvas`, `viewport_remove_canvas`, `viewport_set_canvas_cull_mask`, `viewport_set_canvas_stacking`, `viewport_set_canvas_transform`, `viewport_set_default_canvas_item_texture_filter`, `viewport_set_default_canvas_item_texture_repeat` |
| 2D | `viewport_set_disable_2d`, `viewport_set_global_canvas_transform`, `viewport_set_msaa_2d`, `viewport_set_sdf_oversize_and_scale`, `viewport_set_snap_2d_transforms_to_pixel`, `viewport_set_snap_2d_vertices_to_pixel` |
| Producer | `bake_render_uv2`, `get_test_cube`, `get_test_texture`, `get_white_texture`, `instance_attach_object_instance_id`, `make_sphere_mesh`, `set_boot_image`, `set_boot_image_with_stretch` |
| Producer | `shader_set_path_hint`, `texture_get_path`, `texture_set_path` |

## BaseMaterial3D

| Backlog item | Properties |
|---|---|
| G09 | `texture_filter`, `texture_repeat` |
| G10 | `albedo_color`, `albedo_texture`, `albedo_texture_force_srgb`, `albedo_texture_msdf`, `ao_enabled`, `ao_light_affect`, `ao_on_uv2`, `ao_texture` |
| G10 | `ao_texture_channel`, `bent_normal_enabled`, `bent_normal_texture`, `detail_albedo`, `detail_blend_mode`, `detail_enabled`, `detail_mask`, `detail_normal` |
| G10 | `detail_uv_layer`, `diffuse_mode`, `disable_ambient_light`, `disable_specular_occlusion`, `emission`, `emission_enabled`, `emission_energy_multiplier`, `emission_intensity` |
| G10 | `emission_on_uv2`, `emission_operator`, `emission_texture`, `metallic`, `metallic_specular`, `metallic_texture`, `metallic_texture_channel`, `msdf_outline_size` |
| G10 | `msdf_pixel_range`, `normal_enabled`, `normal_scale`, `normal_texture`, `orm_texture`, `roughness`, `roughness_texture`, `roughness_texture_channel` |
| G10 | `shading_mode`, `specular_mode`, `uv1_offset`, `uv1_scale`, `uv1_triplanar`, `uv1_triplanar_sharpness`, `uv1_world_triplanar`, `uv2_offset` |
| G10 | `uv2_scale`, `uv2_triplanar`, `uv2_triplanar_sharpness`, `uv2_world_triplanar`, `vertex_color_is_srgb`, `vertex_color_use_as_albedo` |
| G11 | `anisotropy`, `anisotropy_enabled`, `anisotropy_flowmap`, `backlight`, `backlight_enabled`, `backlight_texture`, `clearcoat`, `clearcoat_enabled` |
| G11 | `clearcoat_roughness`, `clearcoat_texture`, `heightmap_deep_parallax`, `heightmap_enabled`, `heightmap_flip_binormal`, `heightmap_flip_tangent`, `heightmap_flip_texture`, `heightmap_max_layers` |
| G11 | `heightmap_min_layers`, `heightmap_scale`, `heightmap_texture`, `refraction_enabled`, `refraction_scale`, `refraction_texture`, `refraction_texture_channel`, `rim` |
| G11 | `rim_enabled`, `rim_texture`, `rim_tint`, `subsurf_scatter_enabled`, `subsurf_scatter_skin_mode`, `subsurf_scatter_strength`, `subsurf_scatter_texture`, `subsurf_scatter_transmittance_boost` |
| G11 | `subsurf_scatter_transmittance_color`, `subsurf_scatter_transmittance_depth`, `subsurf_scatter_transmittance_enabled`, `subsurf_scatter_transmittance_texture` |
| G12 | `alpha_antialiasing_edge`, `alpha_antialiasing_mode`, `alpha_hash_scale`, `alpha_scissor_threshold`, `billboard_keep_scale`, `billboard_mode`, `blend_mode`, `cull_mode` |
| G12 | `depth_draw_mode`, `depth_test`, `distance_fade_max_distance`, `distance_fade_min_distance`, `distance_fade_mode`, `fixed_size`, `fov_override`, `grow` |
| G12 | `grow_amount`, `no_depth_test`, `point_size`, `proximity_fade_distance`, `proximity_fade_enabled`, `shadow_to_opacity`, `stencil_color`, `stencil_compare` |
| G12 | `stencil_flags`, `stencil_mode`, `stencil_outline_thickness`, `stencil_reference`, `transparency`, `use_fov_override`, `use_point_size`, `use_z_clip_scale` |
| G12 | `z_clip_scale` |
| G14 | `disable_receive_shadows` |
| G18 | `particles_anim_h_frames`, `particles_anim_loop`, `particles_anim_v_frames`, `use_particle_trails` |
| G25 | `disable_fog` |

## Environment

| Backlog item | Properties |
|---|---|
| G15 | `ambient_light_color`, `ambient_light_energy`, `ambient_light_sky_contribution`, `ambient_light_source`, `background_color`, `background_energy_multiplier`, `background_intensity`, `reflected_light_source` |
| G15 | `sky`, `sky_custom_fov`, `sky_rotation` |
| G15/G32/G33 | `background_mode` |
| G24 | `sdfgi_bounce_feedback`, `sdfgi_cascade0_distance`, `sdfgi_cascades`, `sdfgi_enabled`, `sdfgi_energy`, `sdfgi_max_distance`, `sdfgi_min_cell_size`, `sdfgi_normal_bias` |
| G24 | `sdfgi_probe_bias`, `sdfgi_read_sky_light`, `sdfgi_use_occlusion`, `sdfgi_y_scale` |
| G25 | `fog_aerial_perspective`, `fog_density`, `fog_depth_begin`, `fog_depth_curve`, `fog_depth_end`, `fog_enabled`, `fog_height`, `fog_height_density` |
| G25 | `fog_light_color`, `fog_light_energy`, `fog_mode`, `fog_sky_affect`, `fog_sun_scatter` |
| G26 | `volumetric_fog_albedo`, `volumetric_fog_ambient_inject`, `volumetric_fog_anisotropy`, `volumetric_fog_density`, `volumetric_fog_detail_spread`, `volumetric_fog_emission`, `volumetric_fog_emission_energy`, `volumetric_fog_enabled` |
| G26 | `volumetric_fog_gi_inject`, `volumetric_fog_length`, `volumetric_fog_sky_affect`, `volumetric_fog_temporal_reprojection_amount`, `volumetric_fog_temporal_reprojection_enabled` |
| G28 | `ssao_ao_channel_affect`, `ssao_detail`, `ssao_enabled`, `ssao_horizon`, `ssao_intensity`, `ssao_light_affect`, `ssao_power`, `ssao_radius` |
| G28 | `ssao_sharpness`, `ssil_enabled`, `ssil_intensity`, `ssil_normal_rejection`, `ssil_radius`, `ssil_sharpness`, `ssr_depth_tolerance`, `ssr_enabled` |
| G28 | `ssr_fade_in`, `ssr_fade_out`, `ssr_max_steps` |
| G29 | `adjustment_brightness`, `adjustment_color_correction`, `adjustment_contrast`, `adjustment_enabled`, `adjustment_saturation`, `glow_blend_mode`, `glow_bloom`, `glow_enabled` |
| G29 | `glow_hdr_luminance_cap`, `glow_hdr_scale`, `glow_hdr_threshold`, `glow_intensity`, `glow_levels/1`, `glow_levels/2`, `glow_levels/3`, `glow_levels/4` |
| G29 | `glow_levels/5`, `glow_levels/6`, `glow_levels/7`, `glow_map`, `glow_map_strength`, `glow_mix`, `glow_normalized`, `glow_strength` |
| G29 | `tonemap_agx_contrast`, `tonemap_agx_white`, `tonemap_exposure`, `tonemap_mode`, `tonemap_white` |
| G33 | `background_canvas_max_layer` |
| G36 | `background_camera_feed_id` |

## GeometryInstance3D

| Backlog item | Properties |
|---|---|
| G05 | `material_override` |
| G07 | `custom_aabb`, `extra_cull_margin`, `ignore_occlusion_culling`, `lod_bias`, `visibility_range_begin`, `visibility_range_begin_margin`, `visibility_range_end`, `visibility_range_end_margin` |
| G07 | `visibility_range_fade_mode` |
| G12 | `material_overlay`, `transparency` |
| G14 | `cast_shadow` |
| G22/G23/G24 | `gi_lightmap_scale`, `gi_lightmap_texel_scale`, `gi_mode` |

## Camera3D

| Backlog item | Properties |
|---|---|
| G06 | `cull_mask`, `current`, `far`, `fov`, `frustum_offset`, `h_offset`, `keep_aspect`, `near` |
| G06 | `projection`, `size`, `v_offset` |
| G15 | `environment` |
| G29 | `attributes` |
| G35 | `compositor` |
| Producer | `doppler_tracking` |

## Viewport

| Backlog item | Properties |
|---|---|
| G07 | `mesh_lod_threshold`, `use_occlusion_culling` |
| G09 | `anisotropic_filtering_level`, `texture_mipmap_bias` |
| G14 | `positional_shadow_atlas_16_bits`, `positional_shadow_atlas_quad_0`, `positional_shadow_atlas_quad_1`, `positional_shadow_atlas_quad_2`, `positional_shadow_atlas_quad_3`, `positional_shadow_atlas_size` |
| G29 | `use_debanding` |
| G30 | `fsr_sharpness`, `msaa_3d`, `scaling_3d_scale`, `screen_space_aa`, `vrs_mode`, `vrs_texture`, `vrs_update_mode` |
| G30/G31 | `scaling_3d_mode` |
| G31 | `physics_interpolation_mode`, `use_taa` |
| G32 | `disable_3d`, `own_world_3d`, `world_3d` |
| G33 | `transparent_bg`, `use_hdr_2d` |
| G37 | `use_xr` |
| G39 | `debug_draw` |
| 2D | `canvas_cull_mask`, `canvas_item_default_texture_filter`, `canvas_item_default_texture_repeat`, `canvas_transform`, `global_canvas_transform`, `msaa_2d`, `oversampling`, `oversampling_override` |
| 2D | `sdf_oversize`, `sdf_scale`, `snap_2d_transforms_to_pixel`, `snap_2d_vertices_to_pixel`, `world_2d` |
| Producer | `audio_listener_enable_2d`, `audio_listener_enable_3d`, `gui_disable_input`, `gui_drag_threshold`, `gui_embed_subwindows`, `gui_snap_controls_to_pixels`, `handle_input_locally`, `physics_object_picking` |
| Producer | `physics_object_picking_first_only`, `physics_object_picking_sort` |
