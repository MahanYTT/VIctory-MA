use victory_game::settings::{BLOCK_SIZE, DRAW_DISTANCE_KEYS, Kind, SETTINGS, Target};

#[test]
fn settings_fields_fit_in_the_title_block() {
    for setting in SETTINGS {
        let check_field = |at: usize, width: usize| {
            assert!(
                at <= BLOCK_SIZE - width,
                "{}: {width}-byte field at {at:#x} exceeds {BLOCK_SIZE:#x}-byte block",
                setting.key,
            );
        };

        match setting.target {
            Target::Field { at, kind } => {
                let width = match kind {
                    Kind::Bool => 1,
                    Kind::U32 | Kind::I32 | Kind::F32 => 4,
                };
                check_field(at, width);
            }
            Target::OutputSize {
                width_at,
                height_at,
            } => {
                check_field(width_at, 4);
                check_field(height_at, 4);
            }
            Target::DrawDistance => {
                for key in DRAW_DISTANCE_KEYS {
                    assert!(
                        SETTINGS.iter().any(|s| s.key == key && matches!(s.target, Target::Field { .. })),
                        "draw_distance target {key} must be a block field"
                    );
                }
            }
            target => assert!(
                !target.in_block(),
                "unhandled block target for {}",
                setting.key
            ),
        }
    }
}
