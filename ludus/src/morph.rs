//! Meshes that change shape (docs/spec/ludus.md §9.43): a [`Morph`] beside
//! a drawn entity holds a weight for each of its mesh's targets, set by a
//! system of the game's or by a [`MorphAnimator`] playing the level's clips.

use std::sync::Arc;

use bevy_ecs::prelude::*;
use bevy_time::{Fixed, Time};

use crate::anim::Animator;

/// The weights of the morph targets of the mesh the entity is drawn with.
/// A frame sends the weights that changed, and no vertex.
#[derive(Component, Clone, Debug)]
pub struct Morph {
    pub(crate) morph: ludus_scene::Morph,
    names: Arc<[String]>,
    /// Which of the index's morphs it is.
    index: u32,
    /// Where the level has the weights.
    rest: Arc<[f32]>,
    /// One for each target. Each is drawn as [`Morph::fit`] has it.
    pub weights: Vec<f32>,
    /// What the worker has.
    pub(crate) sent: Vec<f32>,
}

impl Morph {
    /// A morph the scene already has at `rest`.
    pub(crate) fn new(morph: ludus_scene::Morph, names: Arc<[String]>, index: u32, rest: Vec<f32>) -> Self {
        Self { morph, names, index, weights: rest.clone(), sent: rest.clone(), rest: rest.into() }
    }

    /// The number of the target called `name`, if exactly one is.
    pub fn target(&self, name: &str) -> Option<usize> {
        let mut found = self.names.iter().enumerate().filter(|(_, held)| *held == name).map(|(at, _)| at);
        match (found.next(), found.next()) {
            (Some(at), None) => Some(at),
            _ => None,
        }
    }
    /// Set the weight of the target called `name`; `false` if the mesh has
    /// no one such target.
    pub fn weigh(&mut self, name: &str, weight: f32) -> bool {
        match self.target(name).and_then(|at| self.weights.get_mut(at)) {
            Some(held) => {
                *held = weight;
                true
            }
            None => false,
        }
    }
    /// The targets' names, in their order; empty where the mesh gave none.
    pub fn names(&self) -> &[String] {
        &self.names
    }
    /// The weights the level gave it.
    pub fn rest(&self) -> &[f32] {
        &self.rest
    }
    /// The morph's place in the level's index.
    pub fn morph_index(&self) -> u32 {
        self.index
    }

    /// A weight as it is drawn: within `ludus_scene::MAX_WEIGHT` either
    /// way, and none for one that is no number.
    pub fn fit(weight: f32) -> f32 {
        if weight.is_nan() { 0.0 } else { weight.clamp(-ludus_scene::MAX_WEIGHT, ludus_scene::MAX_WEIGHT) }
    }
    /// The weights as they are drawn. One left out is none, one too many
    /// is not read.
    pub(crate) fn now(&self) -> Vec<f32> {
        (0..self.sent.len()).map(|at| self.weights.get(at).copied().map_or(0.0, Self::fit)).collect()
    }
}

/// The clips playing on the [`Morph`] beside it, as an [`Animator`] plays
/// clips on a rig: an entity with both a rig and a morph has one of each.
#[derive(Component, Clone, Debug, Default)]
pub struct MorphAnimator(pub Animator);

/// Move every morph's clips on by one simulation step and weigh its
/// targets. A morph whose animator plays nothing is left as it is.
pub(crate) fn animate(time: Res<Time<Fixed>>, mut morphs: Query<(&mut MorphAnimator, &mut Morph)>) {
    let step = time.delta_secs();
    for (mut animator, mut morph) in &mut morphs {
        if animator.0.layers().is_empty() {
            continue;
        }
        animator.0.advance(step);
        let weights = animator.0.weights(&morph.rest);
        if morph.weights != weights {
            morph.weights = weights;
        }
    }
}
