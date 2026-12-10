//! Saved voices that carry across recordings.
//!
//! A saved voice never names anyone on its own. When a remote sounds like a
//! saved voice, Gravai suggests the name and the user confirms or dismisses it.
//! A profile learns only from speakers the user named and agreed to remember.
//! Renaming a speaker means the earlier name was wrong, so whatever that
//! speaker taught a profile in this session is withdrawn.

use std::collections::{HashMap, HashSet};

use gravai_core::GravaiError;
use gravai_storage::{Database, SpeakerEmbeddingRow};
use serde::Serialize;

use super::bank::{dot, unit};

/// Cosine similarity between a remote's average voice and a saved voice that
/// is enough to suggest the name. Averages are steadier than single turns, so
/// this sits above the per-turn [`super::bank::MATCH_THRESHOLD`].
pub const PROFILE_MATCH_THRESHOLD: f32 = 0.65;
/// The best saved voice must beat the runner-up by this much.
const PROFILE_MARGIN: f32 = 0.05;
/// One line is too little to judge a voice.
const MIN_SUGGEST_LINES: usize = 2;

/// What one automatic speaker sounds like in this session.
pub struct SessionVoice {
    pub speaker: String,
    pub embeddings: Vec<Vec<f32>>,
}

/// A saved voice, ready to compare.
pub struct ProfileVoice {
    pub id: i64,
    pub name: String,
    pub embedding_sum: Vec<f32>,
}

/// "Remote 2 sounds like Alex."
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VoiceSuggestion {
    pub speaker: String,
    pub profile_id: i64,
    pub name: String,
    pub score: f32,
}

/// What a rename means for saved voices.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RenameOutcome {
    pub updated: usize,
    /// Samples withdrawn because the old name was wrong.
    pub withdrawn: usize,
    /// The new name has voiced lines that could be remembered.
    pub can_remember: bool,
    /// A saved voice already has the new name.
    pub profile_exists: bool,
}

/// Labels Gravai makes up. They are never saved as a voice.
pub fn is_automatic_label(name: &str) -> bool {
    let name = name.trim();
    if name.eq_ignore_ascii_case("you") || name.eq_ignore_ascii_case("remote") {
        return true;
    }
    name.strip_prefix("Remote ")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

/// Match automatic speakers to saved voices. Each speaker and each saved
/// voice appears at most once. Names already used in the session and pairs
/// the user dismissed are skipped.
pub fn suggest_voice_profiles(
    voices: &[SessionVoice],
    profiles: &[ProfileVoice],
    taken_names: &HashSet<String>,
    dismissed: &HashSet<(String, i64)>,
) -> Vec<VoiceSuggestion> {
    let profiles: Vec<(&ProfileVoice, Vec<f32>)> = profiles
        .iter()
        .filter(|profile| !taken_names.contains(&profile.name.to_lowercase()))
        .filter_map(|profile| unit(&profile.embedding_sum).map(|centroid| (profile, centroid)))
        .collect();

    let mut candidates: Vec<VoiceSuggestion> = Vec::new();
    for voice in voices {
        if voice.embeddings.len() < MIN_SUGGEST_LINES {
            continue;
        }
        let Some(centroid) = unit(&sum_of_units(&voice.embeddings).0) else {
            continue;
        };
        let mut scored: Vec<(&ProfileVoice, f32)> = profiles
            .iter()
            .filter(|(profile, vector)| {
                vector.len() == centroid.len()
                    && !dismissed.contains(&(voice.speaker.clone(), profile.id))
            })
            .map(|(profile, vector)| (*profile, dot(vector, &centroid)))
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        let Some(&(best, best_score)) = scored.first() else {
            continue;
        };
        if best_score < PROFILE_MATCH_THRESHOLD {
            continue;
        }
        if scored
            .get(1)
            .is_some_and(|(_, runner_up)| best_score - runner_up < PROFILE_MARGIN)
        {
            continue;
        }
        candidates.push(VoiceSuggestion {
            speaker: voice.speaker.clone(),
            profile_id: best.id,
            name: best.name.clone(),
            score: best_score,
        });
    }

    candidates.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut used_speakers = HashSet::new();
    let mut used_profiles = HashSet::new();
    let mut suggestions: Vec<VoiceSuggestion> = candidates
        .into_iter()
        .filter(|candidate| {
            used_speakers.insert(candidate.speaker.clone())
                && used_profiles.insert(candidate.profile_id)
        })
        .collect();
    suggestions.sort_by(|a, b| a.speaker.cmp(&b.speaker));
    suggestions
}

/// Sum of unit-length vectors and how many went in. All must share a length.
fn sum_of_units(embeddings: &[Vec<f32>]) -> (Vec<f32>, usize) {
    let mut total: Vec<f32> = Vec::new();
    let mut count = 0;
    for embedding in embeddings {
        let Some(vector) = unit(embedding) else {
            continue;
        };
        if total.is_empty() {
            total = vector;
        } else if total.len() == vector.len() {
            for (slot, value) in total.iter_mut().zip(vector) {
                *slot += value;
            }
        } else {
            continue;
        }
        count += 1;
    }
    (total, count)
}

fn storage(error: impl std::fmt::Display) -> GravaiError {
    GravaiError::Storage(error.to_string())
}

fn speaker_embeddings<'a>(
    rows: &'a [SpeakerEmbeddingRow],
    speaker: &'a str,
) -> impl Iterator<Item = Vec<f32>> + 'a {
    rows.iter()
        .filter(move |row| row.speaker.as_deref() == Some(speaker))
        .map(|row| row.embedding.clone())
}

/// Suggestions for the automatic speakers in one session.
pub fn session_voice_suggestions(
    db: &Database,
    session_id: &str,
) -> Result<Vec<VoiceSuggestion>, GravaiError> {
    let profiles: Vec<ProfileVoice> = db
        .list_voice_profiles()
        .map_err(storage)?
        .into_iter()
        .map(|profile| ProfileVoice {
            id: profile.id,
            name: profile.name,
            embedding_sum: profile.embedding_sum,
        })
        .collect();
    if profiles.is_empty() {
        return Ok(Vec::new());
    }
    let rows = db
        .speaker_embeddings_for_session(session_id)
        .map_err(storage)?;

    let mut taken_names = HashSet::new();
    let mut by_speaker: HashMap<String, Vec<Vec<f32>>> = HashMap::new();
    for row in &rows {
        let Some(speaker) = row.speaker.as_deref().filter(|name| !name.is_empty()) else {
            continue;
        };
        if row.locked || !is_automatic_label(speaker) {
            taken_names.insert(speaker.to_lowercase());
            continue;
        }
        if speaker == "Remote" {
            continue;
        }
        by_speaker
            .entry(speaker.to_string())
            .or_default()
            .push(row.embedding.clone());
    }
    let voices: Vec<SessionVoice> = by_speaker
        .into_iter()
        .map(|(speaker, embeddings)| SessionVoice {
            speaker,
            embeddings,
        })
        .collect();
    let dismissed: HashSet<(String, i64)> = db
        .voice_dismissals_for_session(session_id)
        .map_err(storage)?
        .into_iter()
        .collect();
    Ok(suggest_voice_profiles(
        &voices,
        &profiles,
        &taken_names,
        &dismissed,
    ))
}

/// Save how `speaker` sounds in this session to a profile: `profile_id`, or
/// the one named after the speaker, created if needed. Returns the profile
/// id, or `None` when the speaker has no voiced lines or an automatic label.
pub fn remember_voice(
    db: &Database,
    session_id: &str,
    speaker: &str,
    profile_id: Option<i64>,
) -> Result<Option<i64>, GravaiError> {
    if is_automatic_label(speaker) {
        return Ok(None);
    }
    let rows = db
        .speaker_embeddings_for_session(session_id)
        .map_err(storage)?;
    let embeddings: Vec<Vec<f32>> = speaker_embeddings(&rows, speaker).collect();
    let (sum, count) = sum_of_units(&embeddings);
    if count == 0 {
        return Ok(None);
    }
    let profile_id = match profile_id {
        Some(id) => id,
        None => db.ensure_voice_profile(speaker).map_err(storage)?,
    };
    db.upsert_voice_sample(profile_id, session_id, speaker, &sum, count)
        .map_err(storage)?;
    Ok(Some(profile_id))
}

/// The user agreed a speaker is the saved voice. Name them in this session
/// and let the profile learn from these lines.
pub fn confirm_voice_suggestion(
    db: &Database,
    session_id: &str,
    speaker: &str,
    profile_id: i64,
) -> Result<String, GravaiError> {
    let name = db
        .voice_profile_name(profile_id)
        .map_err(storage)?
        .ok_or_else(|| GravaiError::NotFound(format!("voice profile {profile_id}")))?;
    db.rename_speaker_in_session(session_id, speaker, &name)
        .map_err(storage)?;
    db.lock_speaker_embeddings(session_id, &name)
        .map_err(storage)?;
    remember_voice(db, session_id, &name, Some(profile_id))?;
    Ok(name)
}

/// Rename a speaker in one session. The old name was wrong, so any profile
/// it taught in this session forgets it. The new name is not learned until
/// the user agrees to remember it.
pub fn rename_session_speaker(
    db: &Database,
    session_id: &str,
    old_speaker: &str,
    new_speaker: &str,
) -> Result<RenameOutcome, GravaiError> {
    let withdrawn = if old_speaker == new_speaker {
        0
    } else {
        db.withdraw_voice_samples(session_id, old_speaker)
            .map_err(storage)?
    };
    let updated = db
        .rename_speaker_in_session(session_id, old_speaker, new_speaker)
        .map_err(storage)?;
    db.lock_speaker_embeddings(session_id, new_speaker)
        .map_err(storage)?;

    let can_remember = !is_automatic_label(new_speaker)
        && db
            .speaker_embeddings_for_session(session_id)
            .map_err(storage)?
            .iter()
            .any(|row| row.speaker.as_deref() == Some(new_speaker));
    let profile_exists = db
        .voice_profile_id_by_name(new_speaker)
        .map_err(storage)?
        .is_some();
    Ok(RenameOutcome {
        updated,
        withdrawn,
        can_remember,
        profile_exists,
    })
}

/// After lines move between speakers, update what this session taught each
/// profile so it matches the final transcript.
pub fn refresh_session_voice_samples(db: &Database, session_id: &str) -> Result<(), GravaiError> {
    let links = db.voice_samples_for_session(session_id).map_err(storage)?;
    if links.is_empty() {
        return Ok(());
    }
    let rows = db
        .speaker_embeddings_for_session(session_id)
        .map_err(storage)?;
    for link in links {
        let embeddings: Vec<Vec<f32>> = speaker_embeddings(&rows, &link.speaker).collect();
        let (sum, count) = sum_of_units(&embeddings);
        if count == 0 {
            db.delete_voice_sample(link.profile_id, session_id)
                .map_err(storage)?;
        } else {
            db.upsert_voice_sample(link.profile_id, session_id, &link.speaker, &sum, count)
                .map_err(storage)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gravai_storage::{SessionRecord, UtteranceRecord};

    fn profile(id: i64, name: &str, vector: Vec<f32>) -> ProfileVoice {
        ProfileVoice {
            id,
            name: name.into(),
            embedding_sum: vector,
        }
    }

    fn voice(speaker: &str, embeddings: Vec<Vec<f32>>) -> SessionVoice {
        SessionVoice {
            speaker: speaker.into(),
            embeddings,
        }
    }

    #[test]
    fn automatic_labels_are_recognised() {
        assert!(is_automatic_label("Remote"));
        assert!(is_automatic_label("Remote 3"));
        assert!(is_automatic_label("You"));
        assert!(!is_automatic_label("Remote team"));
        assert!(!is_automatic_label("Alex"));
    }

    #[test]
    fn a_matching_voice_is_suggested() {
        let voices = vec![voice("Remote 1", vec![vec![1.0, 0.0], vec![0.95, 0.1]])];
        let profiles = vec![
            profile(1, "Alex", vec![2.0, 0.1]),
            profile(2, "Sam", vec![0.0, 1.0]),
        ];
        let suggestions =
            suggest_voice_profiles(&voices, &profiles, &HashSet::new(), &HashSet::new());
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].speaker, "Remote 1");
        assert_eq!(suggestions[0].name, "Alex");
    }

    #[test]
    fn a_distant_voice_or_a_single_line_gets_no_suggestion() {
        let profiles = vec![profile(1, "Alex", vec![1.0, 0.0])];
        let far = vec![voice("Remote 1", vec![vec![0.5, 0.86], vec![0.5, 0.86]])];
        assert!(
            suggest_voice_profiles(&far, &profiles, &HashSet::new(), &HashSet::new()).is_empty()
        );
        let single = vec![voice("Remote 1", vec![vec![1.0, 0.0]])];
        assert!(
            suggest_voice_profiles(&single, &profiles, &HashSet::new(), &HashSet::new()).is_empty()
        );
    }

    #[test]
    fn two_similar_saved_voices_are_too_close_to_call() {
        let voices = vec![voice("Remote 1", vec![vec![1.0, 0.0], vec![1.0, 0.0]])];
        let profiles = vec![
            profile(1, "Alex", vec![0.99, 0.1]),
            profile(2, "Sam", vec![0.99, -0.1]),
        ];
        assert!(
            suggest_voice_profiles(&voices, &profiles, &HashSet::new(), &HashSet::new()).is_empty()
        );
    }

    #[test]
    fn dismissed_and_taken_names_are_skipped() {
        let voices = vec![voice("Remote 1", vec![vec![1.0, 0.0], vec![1.0, 0.0]])];
        let profiles = vec![profile(1, "Alex", vec![1.0, 0.0])];
        let dismissed = HashSet::from([("Remote 1".to_string(), 1)]);
        assert!(suggest_voice_profiles(&voices, &profiles, &HashSet::new(), &dismissed).is_empty());
        let taken = HashSet::from(["alex".to_string()]);
        assert!(suggest_voice_profiles(&voices, &profiles, &taken, &HashSet::new()).is_empty());
    }

    #[test]
    fn a_saved_voice_is_suggested_for_one_speaker_only() {
        let voices = vec![
            voice("Remote 1", vec![vec![1.0, 0.0], vec![1.0, 0.0]]),
            voice("Remote 2", vec![vec![0.9, 0.3], vec![0.9, 0.3]]),
        ];
        let profiles = vec![profile(1, "Alex", vec![1.0, 0.0])];
        let suggestions =
            suggest_voice_profiles(&voices, &profiles, &HashSet::new(), &HashSet::new());
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].speaker, "Remote 1");
    }

    fn session_with_lines(db: &Database, id: &str, lines: &[(&str, Vec<f32>)]) {
        db.create_session(&SessionRecord {
            id: id.into(),
            started_at: "2026-12-10T12:00:00Z".into(),
            ended_at: None,
            duration_seconds: None,
            title: None,
            meeting_app: None,
            state: "stopped".into(),
        })
        .unwrap();
        for (index, (speaker, embedding)) in lines.iter().enumerate() {
            let utterance_id = db
                .insert_utterance(&UtteranceRecord {
                    id: 0,
                    session_id: id.into(),
                    timestamp: "2026-12-10T12:00:01Z".into(),
                    source: "system_audio".into(),
                    speaker: Some((*speaker).into()),
                    text: format!("line {index}"),
                    confidence: None,
                    start_ms: Some(index as i64 * 1_000),
                    end_ms: Some(index as i64 * 1_000 + 900),
                    sentiment_label: None,
                    sentiment_score: None,
                    emotions_json: None,
                    corrected_text: None,
                    correction_status: None,
                    correction_provider: None,
                    corrected_at: None,
                })
                .unwrap();
            db.insert_speaker_embedding(utterance_id, embedding)
                .unwrap();
        }
    }

    #[test]
    fn a_remembered_voice_is_suggested_in_the_next_meeting_after_confirming() {
        let db = Database::open_in_memory().unwrap();
        session_with_lines(
            &db,
            "first",
            &[
                ("Remote 1", vec![1.0, 0.0]),
                ("Remote 1", vec![0.98, 0.1]),
                ("Remote 2", vec![0.0, 1.0]),
            ],
        );
        let outcome = rename_session_speaker(&db, "first", "Remote 1", "Alex").unwrap();
        assert!(outcome.can_remember);
        assert!(!outcome.profile_exists);
        // Nothing is saved until the user agrees.
        assert!(db.list_voice_profiles().unwrap().is_empty());
        let alex = remember_voice(&db, "first", "Alex", None).unwrap().unwrap();
        let saved = db.list_voice_profiles().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].line_count, 2);

        session_with_lines(
            &db,
            "second",
            &[
                ("Remote 1", vec![0.0, 1.0]),
                ("Remote 2", vec![0.99, 0.05]),
                ("Remote 2", vec![1.0, 0.0]),
            ],
        );
        let suggestions = session_voice_suggestions(&db, "second").unwrap();
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].speaker, "Remote 2");
        assert_eq!(suggestions[0].profile_id, alex);

        let name = confirm_voice_suggestion(&db, "second", "Remote 2", alex).unwrap();
        assert_eq!(name, "Alex");
        let saved = db.list_voice_profiles().unwrap();
        assert_eq!(saved[0].line_count, 4);
        assert_eq!(saved[0].session_count, 2);
        assert!(session_voice_suggestions(&db, "second").unwrap().is_empty());
    }

    #[test]
    fn renaming_a_confirmed_speaker_withdraws_it_from_the_old_profile() {
        let db = Database::open_in_memory().unwrap();
        session_with_lines(
            &db,
            "first",
            &[("Alex", vec![1.0, 0.0]), ("Alex", vec![1.0, 0.0])],
        );
        db.lock_speaker_embeddings("first", "Alex").unwrap();
        let alex = remember_voice(&db, "first", "Alex", None).unwrap().unwrap();
        session_with_lines(
            &db,
            "second",
            &[("Remote 1", vec![0.9, 0.2]), ("Remote 1", vec![0.9, 0.2])],
        );
        confirm_voice_suggestion(&db, "second", "Remote 1", alex).unwrap();
        assert_eq!(db.list_voice_profiles().unwrap()[0].session_count, 2);

        let outcome = rename_session_speaker(&db, "second", "Alex", "Sam").unwrap();
        assert_eq!(outcome.withdrawn, 1);
        let saved = db.list_voice_profiles().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "Alex");
        assert_eq!(saved[0].session_count, 1);
        assert_eq!(saved[0].line_count, 2);
    }

    #[test]
    fn a_profile_learned_from_one_wrong_name_is_removed_on_rename() {
        let db = Database::open_in_memory().unwrap();
        session_with_lines(
            &db,
            "only",
            &[("Remote 1", vec![1.0, 0.0]), ("Remote 1", vec![1.0, 0.0])],
        );
        rename_session_speaker(&db, "only", "Remote 1", "Alx").unwrap();
        remember_voice(&db, "only", "Alx", None).unwrap();
        rename_session_speaker(&db, "only", "Alx", "Alex").unwrap();
        assert!(db.list_voice_profiles().unwrap().is_empty());
    }

    #[test]
    fn automatic_labels_are_never_remembered() {
        let db = Database::open_in_memory().unwrap();
        session_with_lines(&db, "only", &[("Remote 1", vec![1.0, 0.0])]);
        assert_eq!(remember_voice(&db, "only", "Remote 1", None).unwrap(), None);
        let outcome = rename_session_speaker(&db, "only", "Remote 1", "Remote 4").unwrap();
        assert!(!outcome.can_remember);
    }

    #[test]
    fn refreshing_follows_lines_that_moved_after_clustering() {
        let db = Database::open_in_memory().unwrap();
        session_with_lines(
            &db,
            "only",
            &[("Alex", vec![1.0, 0.0]), ("Remote 1", vec![1.0, 0.0])],
        );
        db.lock_speaker_embeddings("only", "Alex").unwrap();
        remember_voice(&db, "only", "Alex", None).unwrap();
        assert_eq!(db.list_voice_profiles().unwrap()[0].line_count, 1);
        let remote = db
            .speaker_embeddings_for_session("only")
            .unwrap()
            .into_iter()
            .find(|row| row.speaker.as_deref() == Some("Remote 1"))
            .unwrap();
        db.update_utterance_speaker(remote.utterance_id, "Alex")
            .unwrap();
        refresh_session_voice_samples(&db, "only").unwrap();
        assert_eq!(db.list_voice_profiles().unwrap()[0].line_count, 2);
    }
}
