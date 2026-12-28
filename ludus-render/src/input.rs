//! Input waiting to be told to the scene's owner.

use std::collections::VecDeque;

use fresco_3d::{Input, MAX_INPUT_BATCH, MAX_INPUT_PLACE};

/// The most events kept for an owner that does not take them.
pub const MAX_WAITING: usize = 256;

/// What the player did and the owner was not told yet. Nothing is kept
/// before the owner asks.
#[derive(Default)]
pub struct Queue {
    wanted: bool,
    waiting: VecDeque<Input>,
}

impl Queue {
    pub fn want(&mut self) {
        self.wanted = true;
    }
    pub fn wanted(&self) -> bool {
        self.wanted
    }

    /// Keep `event`. Of pointer moves that follow each other only the last
    /// is kept. A queue that is full is emptied, with word that it was.
    pub fn note(&mut self, event: Input) {
        if !self.wanted {
            return;
        }
        let near = |v: f32| v.clamp(-MAX_INPUT_PLACE, MAX_INPUT_PLACE);
        let event = match event {
            Input::Pointer { x, y } => Input::Pointer { x: near(x), y: near(y) },
            Input::Button { x, y, button, pressed, modifiers } => {
                Input::Button { x: near(x), y: near(y), button, pressed, modifiers }
            }
            Input::Scroll { dx, dy, phase } => Input::Scroll { dx: near(dx), dy: near(dy), phase },
            Input::Key { .. } | Input::Focus { .. } | Input::Lost => event,
        };
        // What is left is a place that is no number: it can't be told, and
        // it may have been a button let go.
        let event = if event.valid() { event } else { Input::Lost };
        if let (Input::Pointer { .. }, Some(last @ Input::Pointer { .. })) = (event, self.waiting.back_mut()) {
            *last = event;
            return;
        }
        if self.waiting.len() >= MAX_WAITING {
            self.waiting.clear();
            self.waiting.push_back(Input::Lost);
        }
        self.waiting.push_back(event);
    }

    /// The oldest events as one batch's payload, or `None` if none wait.
    pub fn batch(&mut self) -> Option<Vec<u8>> {
        let count = self.waiting.len().min(MAX_INPUT_BATCH);
        (count > 0).then(|| self.waiting.drain(..count).flat_map(|event| event.to_wire()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fresco_3d::input_batch;

    fn key(usage: u16) -> Input {
        Input::Key { usage, pressed: true, repeat: false, modifiers: 0 }
    }

    #[test]
    fn input_is_kept_once_wanted_with_moves_merged_and_never_past_the_most() {
        let mut queue = Queue::default();
        queue.note(key(1));
        assert_eq!(queue.batch(), None, "nobody asked");
        queue.want();
        assert_eq!(queue.batch(), None, "nor is what came before told later");

        // A thousand moves are the last one; a press between two moves
        // keeps both, in order.
        let press = Input::Button { x: 2.0, y: 0.0, button: 0, pressed: true, modifiers: 0 };
        for x in 0..1000u16 {
            queue.note(Input::Pointer { x: f32::from(x), y: 0.0 });
        }
        queue.note(press);
        queue.note(Input::Pointer { x: 5.0, y: 0.0 });
        let moved = |x: f32| Input::Pointer { x, y: 0.0 };
        assert_eq!(input_batch(&queue.batch().unwrap()), Some(vec![moved(999.0), press, moved(5.0)]));

        // As many as there is room for come out whole, a batch at a time.
        let most = MAX_WAITING as u16;
        (0..most).for_each(|usage| queue.note(key(usage)));
        let mut told = Vec::new();
        while let Some(batch) = queue.batch() {
            told.extend(input_batch(&batch).unwrap());
        }
        assert_eq!(told, (0..most).map(key).collect::<Vec<_>>());
        // One more, and what waited is gone; the owner is told so first.
        (0..=most).for_each(|usage| queue.note(key(usage)));
        assert_eq!(input_batch(&queue.batch().unwrap()), Some(vec![Input::Lost, key(most)]));

        // A place out of range is brought to its edge; one that is no
        // number is never sent.
        queue.note(Input::Pointer { x: f32::INFINITY, y: -3e7 });
        queue.note(Input::Button { x: f32::NAN, y: 0.0, button: 0, pressed: false, modifiers: 0 });
        let edge = Input::Pointer { x: MAX_INPUT_PLACE, y: -MAX_INPUT_PLACE };
        assert_eq!(input_batch(&queue.batch().unwrap()), Some(vec![edge, Input::Lost]));
    }
}
