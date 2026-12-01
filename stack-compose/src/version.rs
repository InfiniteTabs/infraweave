//! Picks a module version for an OpenTofu constraint. OpenTofu's `~> 1.2` means `>= 1.2, < 2.0`,
//! unlike Cargo's, so constraints are matched here rather than by `semver::VersionReq`. The track
//! is the semver prerelease (`0.1.3-dev`); callers query one track, so comparisons ignore it.

use semver::Version;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum SelectError {
    #[error("\"{constraint}\" is not a valid version constraint: {message}")]
    InvalidConstraint { constraint: String, message: String },
    #[error(
        "no published version matches \"{constraint}\" (available: {})",
        format_available(available)
    )]
    NoMatch {
        constraint: String,
        available: Vec<String>,
    },
}

fn format_available(available: &[String]) -> String {
    if available.is_empty() {
        return "none".to_string();
    }
    available.join(", ")
}

/// The highest version in `available` (spelled as there) satisfying every comma-separated
/// constraint. A bare version is an exact pin that may omit the track suffix (`0.1.3` finds
/// `0.1.3-dev`); naming a different prerelease does not match.
pub fn select(constraint: &str, available: &[String]) -> Result<String, SelectError> {
    let constraints = parse_constraints(constraint)?;

    available
        .iter()
        .filter_map(|candidate| {
            let version = Version::parse(candidate).ok()?;
            constraints
                .iter()
                .all(|c| c.matches(&version))
                .then_some((version, candidate))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, candidate)| candidate.clone())
        .ok_or_else(|| SelectError::NoMatch {
            constraint: constraint.to_string(),
            available: available.to_vec(),
        })
}

/// The release track that carries no prerelease suffix.
pub const STABLE_TRACK: &str = "stable";

/// The track a constraint asks for: its prerelease (`~> 0.1-dev` asks for `dev`), or stable when it
/// names none, since a prerelease is opt-in. A registry-form source takes its track from this.
pub fn track_of_constraint(constraint: &str) -> String {
    parse_constraints(constraint)
        .ok()
        .and_then(|constraints| {
            constraints
                .iter()
                .map(|constraint| &constraint.version.pre)
                .find(|pre| !pre.is_empty())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| STABLE_TRACK.to_string())
}

/// The version to fetch directly when `constraint` pins one, with the track suffix filled in.
/// `None` for ranges, partial versions, other prereleases and build metadata, which need a listing.
pub fn exact_pin_for_track(constraint: &str, track: &str) -> Option<String> {
    let constraint = constraint.trim();
    let constraint = match constraint.strip_prefix('=') {
        Some(rest) => rest.trim(),
        None if !constraint.starts_with(['~', '>', '<', '!']) => constraint,
        None => return None,
    };

    let version = Version::parse(constraint).ok()?;
    if !version.build.is_empty() {
        return None;
    }

    let numbers = format!("{}.{}.{}", version.major, version.minor, version.patch);
    match (version.pre.as_str(), track) {
        ("", "stable") => Some(numbers),
        ("", track) => Some(format!("{numbers}-{track}")),
        (pre, track) if pre == track => Some(format!("{numbers}-{pre}")),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    Equal,
    NotEqual,
    Greater,
    GreaterOrEqual,
    Less,
    LessOrEqual,
    /// `~>`: at least this version; only the rightmost written component may increment.
    Pessimistic,
}

/// A version as written, remembering how many components were given (`~> 1.2` vs `~> 1.2.0`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PartialVersion {
    major: u64,
    minor: u64,
    patch: u64,
    components: usize,
    pre: semver::Prerelease,
}

impl PartialVersion {
    fn to_version(&self) -> Version {
        Version {
            major: self.major,
            minor: self.minor,
            patch: self.patch,
            pre: semver::Prerelease::EMPTY,
            build: semver::BuildMetadata::EMPTY,
        }
    }

    /// The exclusive upper bound implied by `~>`.
    fn pessimistic_bound(&self) -> Version {
        match self.components {
            // `~> 1.2.3` allows 1.2.x
            3 => Version::new(self.major, self.minor + 1, 0),
            // `~> 1.2` allows 1.x, and `~> 1` allows 1.x too
            _ => Version::new(self.major + 1, 0, 0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Constraint {
    operator: Operator,
    version: PartialVersion,
}

impl Constraint {
    fn matches(&self, candidate: &Version) -> bool {
        // The track is fixed by the source, so compare release numbers only; semver's own rules
        // would reject every prerelease, i.e. every non-stable track.
        let numbers = Version::new(candidate.major, candidate.minor, candidate.patch);
        let wanted = self.version.to_version();

        match self.operator {
            Operator::Equal => numbers == wanted && self.prerelease_matches(candidate),
            Operator::NotEqual => !(numbers == wanted && self.prerelease_matches(candidate)),
            Operator::Greater => numbers > wanted,
            Operator::GreaterOrEqual => numbers >= wanted,
            Operator::Less => numbers < wanted,
            Operator::LessOrEqual => numbers <= wanted,
            Operator::Pessimistic => {
                numbers >= wanted && numbers < self.version.pessimistic_bound()
            }
        }
    }

    /// An omitted prerelease matches any track; a written one has to match exactly.
    fn prerelease_matches(&self, candidate: &Version) -> bool {
        self.version.pre.is_empty() || self.version.pre == candidate.pre
    }
}

fn parse_constraints(input: &str) -> Result<Vec<Constraint>, SelectError> {
    let constraints: Result<Vec<Constraint>, String> = input
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(parse_constraint)
        .collect();

    match constraints {
        Ok(constraints) if constraints.is_empty() => Err(SelectError::InvalidConstraint {
            constraint: input.to_string(),
            message: "constraint is empty".to_string(),
        }),
        Ok(constraints) => Ok(constraints),
        Err(message) => Err(SelectError::InvalidConstraint {
            constraint: input.to_string(),
            message,
        }),
    }
}

/// Longest operators first, so `>=` is not read as `>`.
const OPERATORS: [(&str, Operator); 7] = [
    ("~>", Operator::Pessimistic),
    (">=", Operator::GreaterOrEqual),
    ("<=", Operator::LessOrEqual),
    ("!=", Operator::NotEqual),
    ("=", Operator::Equal),
    (">", Operator::Greater),
    ("<", Operator::Less),
];

fn parse_constraint(input: &str) -> Result<Constraint, String> {
    let (operator, rest) = OPERATORS
        .iter()
        .find_map(|(token, operator)| input.strip_prefix(token).map(|rest| (*operator, rest)))
        .unwrap_or((Operator::Equal, input));

    Ok(Constraint {
        operator,
        version: parse_partial_version(rest.trim())?,
    })
}

fn parse_partial_version(input: &str) -> Result<PartialVersion, String> {
    if input.is_empty() {
        return Err("expected a version after the operator".to_string());
    }

    // Build metadata plays no part in matching.
    let without_build = input.split('+').next().unwrap_or(input);
    let (numbers, pre) = match without_build.split_once('-') {
        Some((numbers, pre)) => (
            numbers,
            semver::Prerelease::new(pre)
                .map_err(|e| format!("invalid prerelease \"{pre}\": {e}"))?,
        ),
        None => (without_build, semver::Prerelease::EMPTY),
    };

    let parts: Vec<&str> = numbers.split('.').collect();
    if parts.len() > 3 {
        return Err(format!(
            "\"{numbers}\" has {} components; expected at most 3",
            parts.len()
        ));
    }

    let mut components = [0u64; 3];
    for (index, part) in parts.iter().enumerate() {
        components[index] = part
            .parse::<u64>()
            .map_err(|_| format!("\"{part}\" is not a version number"))?;
    }

    Ok(PartialVersion {
        major: components[0],
        minor: components[1],
        patch: components[2],
        components: parts.len(),
        pre,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn versions(list: &[&str]) -> Vec<String> {
        list.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn exact_version_matches_itself() {
        let available = versions(&["0.1.2-dev", "0.1.3-dev", "0.2.0-dev"]);
        assert_eq!(select("0.1.3-dev", &available).unwrap(), "0.1.3-dev");
        assert_eq!(select("= 0.1.3-dev", &available).unwrap(), "0.1.3-dev");
    }

    #[test]
    fn exact_version_may_omit_the_track_suffix() {
        let available = versions(&["0.1.2-dev", "0.1.3-dev"]);
        assert_eq!(select("0.1.3", &available).unwrap(), "0.1.3-dev");
    }

    #[test]
    fn exact_version_does_not_cross_to_a_different_prerelease() {
        let available = versions(&["0.1.3-dev"]);
        assert!(matches!(
            select("0.1.3-beta", &available),
            Err(SelectError::NoMatch { .. })
        ));
    }

    #[test]
    fn exact_version_that_does_not_exist_lists_what_does() {
        let error = select("9.9.9-dev", &versions(&["0.1.2-dev"])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "no published version matches \"9.9.9-dev\" (available: 0.1.2-dev)"
        );
    }

    #[test]
    fn pessimistic_with_three_components_pins_the_minor() {
        let available = versions(&["0.1.2-dev", "0.1.9-dev", "0.2.0-dev"]);
        assert_eq!(select("~> 0.1.0", &available).unwrap(), "0.1.9-dev");
    }

    #[test]
    fn pessimistic_with_two_components_allows_the_minor_to_move() {
        // Cargo's `^0.1` would pick 0.1.9 here.
        let available = versions(&["0.1.9-dev", "0.2.0-dev", "1.0.0-dev"]);
        assert_eq!(select("~> 0.1", &available).unwrap(), "0.2.0-dev");
    }

    #[test]
    fn pessimistic_with_two_components_on_a_nonzero_major() {
        let available = versions(&["1.2.0", "1.9.0", "2.0.0"]);
        assert_eq!(select("~> 1.2", &available).unwrap(), "1.9.0");
    }

    #[test]
    fn constraints_match_across_a_prerelease_track() {
        let available = versions(&["1.0.0-beta", "1.4.0-beta", "2.0.0-beta"]);
        assert_eq!(select(">= 1.0, < 2.0", &available).unwrap(), "1.4.0-beta");
    }

    #[test]
    fn constraints_work_on_the_stable_track_too() {
        let available = versions(&["1.0.0", "1.4.0", "2.0.0"]);
        assert_eq!(select("~> 1.0", &available).unwrap(), "1.4.0");
    }

    #[test]
    fn every_constraint_in_a_list_must_hold() {
        let available = versions(&["1.0.0", "1.5.0", "1.9.0"]);
        assert_eq!(
            select(">= 1.0, != 1.9.0, < 2.0", &available).unwrap(),
            "1.5.0"
        );
    }

    #[test]
    fn strict_inequalities_exclude_the_boundary() {
        let available = versions(&["1.0.0", "2.0.0"]);
        assert_eq!(select("> 1.0.0", &available).unwrap(), "2.0.0");
        assert_eq!(select("< 2.0.0", &available).unwrap(), "1.0.0");
    }

    #[test]
    fn operators_may_be_written_without_a_space() {
        let available = versions(&["1.0.0", "1.4.0", "2.0.0"]);
        assert_eq!(select(">=1.0,<2.0", &available).unwrap(), "1.4.0");
        assert_eq!(select("~>1.0", &available).unwrap(), "1.4.0");
    }

    #[test]
    fn build_metadata_is_preserved_verbatim() {
        let available = versions(&["0.0.36-dev+test.10"]);
        assert_eq!(select("~> 0.0", &available).unwrap(), "0.0.36-dev+test.10");
    }

    #[test]
    fn unparseable_versions_are_skipped_rather_than_fatal() {
        let available = versions(&["not-a-version", "0.1.0-dev"]);
        assert_eq!(select("~> 0.1", &available).unwrap(), "0.1.0-dev");
    }

    #[test]
    fn a_nonsense_constraint_is_reported_as_such() {
        let error = select("definitely not a constraint", &versions(&["0.1.0"])).unwrap_err();
        assert!(
            matches!(error, SelectError::InvalidConstraint { .. }),
            "{error:?}"
        );
        assert!(error
            .to_string()
            .contains("is not a valid version constraint"));
    }

    #[test]
    fn an_operator_with_no_version_is_reported() {
        assert!(matches!(
            select(">=", &versions(&["0.1.0"])),
            Err(SelectError::InvalidConstraint { .. })
        ));
    }

    #[test]
    fn too_many_components_is_reported() {
        assert!(matches!(
            select("1.2.3.4", &versions(&["0.1.0"])),
            Err(SelectError::InvalidConstraint { .. })
        ));
    }

    #[test]
    fn no_published_versions_at_all() {
        let error = select("~> 0.1", &[]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "no published version matches \"~> 0.1\" (available: none)"
        );
    }

    #[test]
    fn exact_pin_fills_in_the_track_suffix() {
        assert_eq!(
            exact_pin_for_track("0.1.3", "dev").as_deref(),
            Some("0.1.3-dev")
        );
        assert_eq!(
            exact_pin_for_track("= 0.1.3", "dev").as_deref(),
            Some("0.1.3-dev")
        );
    }

    #[test]
    fn exact_pin_on_the_stable_track_has_no_suffix() {
        assert_eq!(
            exact_pin_for_track("1.2.3", "stable").as_deref(),
            Some("1.2.3")
        );
    }

    #[test]
    fn exact_pin_keeps_a_matching_suffix() {
        assert_eq!(
            exact_pin_for_track("0.1.3-dev", "dev").as_deref(),
            Some("0.1.3-dev")
        );
    }

    #[test]
    fn a_mismatched_suffix_needs_the_full_listing() {
        assert_eq!(exact_pin_for_track("0.1.3-beta", "dev"), None);
    }

    #[test]
    fn ranges_and_partial_versions_need_the_full_listing() {
        for constraint in ["~> 0.1", ">= 1.0", "< 2.0", "!= 1.0.0", "1.2", "1"] {
            assert_eq!(
                exact_pin_for_track(constraint, "dev"),
                None,
                "{constraint} should not be treated as an exact pin"
            );
        }
    }

    #[test]
    fn build_metadata_needs_the_full_listing() {
        assert_eq!(exact_pin_for_track("0.0.36-dev+test.10", "dev"), None);
    }

    #[test]
    fn an_exact_pin_agrees_with_select() {
        let available = versions(&["0.1.2-dev", "0.1.3-dev"]);
        let pin = exact_pin_for_track("0.1.3", "dev").expect("is a pin");
        assert_eq!(select("0.1.3", &available).unwrap(), pin);
    }

    #[test]
    fn a_single_component_constraint_bounds_the_major() {
        let available = versions(&["1.0.0", "1.9.9", "2.0.0"]);
        assert_eq!(select("~> 1", &available).unwrap(), "1.9.9");
    }

    #[test]
    fn a_constraint_says_which_track_it_wants() {
        assert_eq!(track_of_constraint("0.3.4-dev"), "dev");
        assert_eq!(track_of_constraint("0.3.4-dev+abc"), "dev");
        assert_eq!(track_of_constraint("~> 0.1-dev"), "dev");
        assert_eq!(track_of_constraint("= 1.0.0-beta"), "beta");
        assert_eq!(track_of_constraint(">= 1.0.0-dev, < 2.0.0"), "dev");

        assert_eq!(track_of_constraint("0.0.2"), "stable");
        assert_eq!(track_of_constraint("~> 0.1"), "stable");
        assert_eq!(track_of_constraint(""), "stable");
        assert_eq!(track_of_constraint("not a version"), "stable");
    }

    #[test]
    fn a_track_constraint_still_matches_the_versions_on_that_track() {
        let available = versions(&["0.1.2-dev", "0.1.9-dev", "0.2.0-dev"]);
        assert_eq!(select("~> 0.1-dev", &available).unwrap(), "0.2.0-dev");
        assert_eq!(select("~> 0.1.0-dev", &available).unwrap(), "0.1.9-dev");
        assert_eq!(
            select("~> 0.1-dev", &available).unwrap(),
            select("~> 0.1", &available).unwrap(),
            "the track is chosen by the caller; the constraint only compares numbers"
        );
    }
}
