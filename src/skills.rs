//! Embedded Paceyard skill and coordinator dispatch instructions.

pub const SKILL_PATH: &str = "skills/paceyard/SKILL.md";

const PACEYARD_SKILL: &str = include_str!("../skills/paceyard/SKILL.md");

/// Returns the embedded Paceyard skill markdown (`skills/paceyard/SKILL.md`).
pub fn paceyard_skill() -> &'static str {
    PACEYARD_SKILL
}

/// Returns the coordinator dispatch section embedded in the skill.
pub fn dispatch_section() -> &'static str {
    match PACEYARD_SKILL.split_once("## Coordinate a run\n") {
        Some((_, section)) => section.trim(),
        None => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_and_dispatch_are_embedded() {
        let skill = paceyard_skill();
        assert!(skill.contains("name: paceyard"));
        assert!(skill.contains("<paceyard-messages>"));
        let dispatch = dispatch_section();
        assert!(dispatch.starts_with("1. Call `plan` once"));
        assert!(dispatch.contains("[paceyard run=... step=... token=...]"));
        assert!(dispatch.contains("paceyard exec -- codex exec"));
    }
}
