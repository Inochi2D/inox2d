use std::cmp::Ordering;
use std::collections::HashMap;
use std::mem::swap;
use std::ops::Range;

use glam::{Vec2, Vec3, Vec3Swizzles};

use crate::math::deform::{foreign_mesh_combine, linear_combine, Deform};
use crate::math::triangle::MeshBitMask;
use crate::node::components::{DeformSource, DeformStack, Mesh, MeshGroupDeform, TransformStore};
use crate::puppet::{InoxNodeTree, Query};
use crate::render::{InoxNodeUuid, TexturedMeshRenderCtx};

fn split_ranges<'a, T>(
	array: &'a mut [T],
	mut r1: Range<usize>,
	mut r2: Range<usize>,
) -> Option<(&'a mut [T], &'a mut [T])> {
	let swapped = r2.start < r1.start;
	if swapped {
		swap(&mut r1, &mut r2);
	}

	//At this point R2 is guaranteed to be after R1
	if r2.start < r1.end {
		return None;
	}

	let (array_1, array_2) = array.split_at_mut(r1.end);
	let (_array_garbo, array_1) = array_1.split_at_mut(r1.start);
	let (_array_garbo, array_2) = array_2.split_at_mut(r2.start - r1.end);
	let (array_2, _array_garbo) = array_2.split_at_mut(r2.end - r2.start);

	if swapped {
		Some((array_2, array_1))
	} else {
		Some((array_1, array_2))
	}
}

impl DeformStack {
	pub(crate) fn new(deform_len: usize) -> Self {
		Self {
			deform_len,
			stack: HashMap::new(),
		}
	}

	/// Reset the stack. Ready to receive deformations for one frame.
	pub(crate) fn reset(&mut self) {
		for enabled_deform in self.stack.values_mut() {
			enabled_deform.0 = false;
		}
	}

	/// Combine the deformations received so far according to some rules, and write to the result
	pub(crate) fn combine(
		&self,
		uuid: InoxNodeUuid,
		_nodes: &InoxNodeTree,
		node_comps: &mut impl Query,
		result: &mut [Vec2],
		vert_offset: usize,
		vert_len: usize,
	) {
		if vert_len != self.deform_len {
			panic!(
				"Required output deform dimensions {} different from what DeformStack is initialized with ({}).",
				vert_len, self.deform_len
			);
		}

		result[vert_offset..(vert_offset + vert_len)]
			.iter_mut()
			.for_each(|deform| *deform = Vec2::ZERO);

		// MeshGroups will apply their deformation after any Direct deform
		// sources if the source MeshGroup is `dynamic` and the target has a
		// Mesh. To account for this, we need to sort the stack.
		let has_mesh = node_comps.get::<Mesh>(uuid).is_some();
		let mut stack = self.stack.iter().collect::<Vec<_>>();
		stack.sort_by(|(_, (_, l_deform)), (_, (_, r_deform))| {
			let (l_is_update_step, l_is_dynamic) = match l_deform {
				Deform::Direct(_) => (true, false),
				Deform::Source(_, is_dynamic, _) => (false, *is_dynamic),
			};
			let (r_is_update_step, r_is_dynamic) = match r_deform {
				Deform::Direct(_) => (true, false),
				Deform::Source(_, is_dynamic, _) => (false, *is_dynamic),
			};

			let l_is_postprocess = has_mesh && l_is_dynamic;
			let r_is_postprocess = has_mesh && r_is_dynamic;

			if r_is_postprocess && !l_is_postprocess {
				Ordering::Less
			} else if l_is_postprocess && !r_is_postprocess {
				Ordering::Greater
			} else if r_is_update_step && !l_is_update_step {
				Ordering::Less
			} else if l_is_update_step && !r_is_update_step {
				Ordering::Greater
			} else {
				Ordering::Equal
			}
		});

		for (src, (enabled, deform)) in stack {
			if *enabled {
				match *deform {
					Deform::Direct(ref direct_deform) => {
						linear_combine(direct_deform, &mut result[vert_offset..(vert_offset + vert_len)]);
					}
					Deform::Source(reverse_matrix, is_dynamic, translate_children) => {
						let DeformSource::MeshGroup(source_node) = src else {
							panic!("Source deform application through params is not supported (or meaningful)");
						};
						let Some(foreign_mesh) = node_comps.get::<Mesh>(*source_node) else {
							continue;
						};

						// NOTE: Inochi2D tests for nodes that subclass
						// Drawable, except our Drawable component is applied
						// to things that have blending parameters; while
						// Inochi2D uses it for things that have a Mesh.
						let node_is_mesh = node_comps.get::<Mesh>(uuid).is_some();
						if !(translate_children || node_is_mesh) {
							continue;
						}

						if *source_node == uuid {
							eprintln!("Self-referential deformation is not permitted on node {:?}", uuid);
							continue;
						}

						let Some((my_deform, foreign_deform)) =
							(if let Some(foreign_render_ctx) = node_comps.get::<TexturedMeshRenderCtx>(*source_node) {
								let foreign_offset = foreign_render_ctx.vert_offset as usize;
								let foreign_len = foreign_render_ctx.vert_len;

								let Some((my_deform, foreign_deform)) = split_ranges(
									result,
									vert_offset..(vert_offset + vert_len),
									foreign_offset..(foreign_offset + foreign_len),
								) else {
									eprintln!(
										"They're disjoint?! {:?}, {:?}",
										vert_offset..(vert_offset + vert_len),
										foreign_offset..(foreign_offset + foreign_len)
									);
									continue;
								};

								Some((my_deform, &*foreign_deform))
							} else if let Some(mesh_deform_buffer) = node_comps.get::<MeshGroupDeform>(*source_node) {
								Some((
									&mut result[vert_offset..(vert_offset + vert_len)],
									&mesh_deform_buffer.deform[..],
								))
							} else {
								panic!("Node {:?} is missing a valid location to store deforms.", source_node);
							})
						else {
							continue;
						};

						// If the foreign deform is empty, don't apply the deform.
						if foreign_deform.len() == 0 {
							continue;
						}

						if let Some(result_mesh) = node_comps.get::<Mesh>(uuid) {
							foreign_mesh_combine(
								foreign_mesh,
								foreign_deform,
								node_comps.get::<MeshBitMask>(*source_node).unwrap(),
								result_mesh,
								reverse_matrix,
								my_deform,
								is_dynamic,
							);
						} else {
							let result_mesh = Mesh {
								vertices: vec![node_comps
									.get::<TransformStore>(uuid)
									.unwrap()
									.relative
									.translation
									.xy()],
								uvs: vec![],
								indices: vec![],
								origin: Vec2::ZERO,
							};
							let mut result_deform = vec![Vec2::ZERO];

							foreign_mesh_combine(
								foreign_mesh,
								foreign_deform,
								node_comps.get::<MeshBitMask>(*source_node).unwrap(),
								&result_mesh,
								reverse_matrix,
								&mut result_deform,
								is_dynamic,
							);

							let target_xform = node_comps.get_mut::<TransformStore>(uuid).unwrap();
							target_xform.relative.translation += Vec3::new(result_deform[0].x, result_deform[0].y, 0.0);
						}

						let source_xform = node_comps.get::<TransformStore>(*source_node).cloned().unwrap();

						if let Some(target_xform) = node_comps.get_mut::<TransformStore>(uuid) {
							if is_dynamic {
								target_xform.relative = source_xform.relative.clone();
							}
						}
					}
				}
			}
		}
	}

	/// Submit a deform from a source for a node.
	pub(crate) fn push(&mut self, src: DeformSource, mut deform: Deform) {
		match deform {
			Deform::Direct(ref direct_deform) => {
				if direct_deform.len() != self.deform_len {
					panic!("A direct deform with non-matching dimensions is submitted to a node.");
				}

				self.stack
					.entry(src)
					.and_modify(|enabled_deform| {
						if enabled_deform.0 {
							panic!("A same source submitted deform twice for a same node within one frame.")
						}
						enabled_deform.0 = true;

						swap(&mut enabled_deform.1, &mut deform);
					})
					.or_insert((true, deform));
			}
			Deform::Source(_reverse_matrix, _is_dynamic, _translate_children) => {
				let DeformSource::MeshGroup(_source_node) = src else {
					panic!("Source deform application through params is not supported (or meaningful)");
				};

				self.stack
					.entry(src)
					.and_modify(|(enabled, old_deform)| {
						if *enabled {
							panic!("A same source submitted deform twice for a same node within one frame.")
						}
						*enabled = true;

						swap(old_deform, &mut deform);
					})
					.or_insert((true, deform));
			}
		}
	}
}
