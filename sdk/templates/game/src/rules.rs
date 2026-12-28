//! The rules: the arrow keys (or W A S D) push the ball, and one that falls
//! off the floor, or the space bar, puts it back where it started.

use ludus::prelude::*;

/// How hard a held direction pushes: the level's value `push`.
#[derive(Resource)]
struct Push(f32);

/// The ball, and where it starts.
#[derive(Resource)]
struct Ball {
    body: Body,
    entity: Entity,
    start: Vec3,
}

pub fn rules(game: &mut Game) -> Result<(), String> {
    let push = game.values().number("push")? as f32;
    let entity = game.named("ball").ok_or("the level has no ball")?;
    let start = game.transform(entity).ok_or("the ball stands nowhere")?.translation;
    let body = *game.app.world().get::<Body>(entity).ok_or("the ball is no body")?;
    game.app.insert_resource(Push(push)).insert_resource(Ball { body, entity, start });
    game.app.add_systems(FixedUpdate, (steer, start_again).in_set(Simulate::Control));
    Ok(())
}

/// Sixty times a second: what is held pushes the ball.
fn steer(input: Res<Input>, push: Res<Push>, ball: Res<Ball>, mut physics: ResMut<Physics>) {
    let way = Vec3::new(input.axis(Button::LEFT, Button::RIGHT), 0.0, input.axis(Button::UP, Button::DOWN));
    if way != Vec3::ZERO {
        physics.push(ball.body, way * push.0);
    }
}

fn start_again(input: Res<Input>, ball: Res<Ball>, at: Query<&Transform>, mut physics: ResMut<Physics>) {
    let fallen = at.get(ball.entity).is_ok_and(|at| at.translation.y < -10.0);
    if fallen || input.held(Button::ACTION) {
        physics.place(ball.body, ball.start);
    }
}
