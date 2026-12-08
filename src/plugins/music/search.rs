//! Fuzzy song search on top of Navidrome's.
//!
//! Navidrome's `search3` only finds songs that contain every word of the
//! query, so a single typo finds nothing. We ask it for the whole query and,
//! when that comes up short, for each word (and word start) on its own, then
//! rank everything found by how well the song's title, artist and album
//! match the query, typos forgiven.

use std::collections::HashSet;

use anyhow::Result;
use futures_util::future::join_all;

use super::subsonic::{Song, Subsonic};

/// Songs asked for in the whole-query search.
const POOL: usize = 50;
/// Songs asked for in each single-word search.
const WORD_POOL: usize = 25;
/// Most single-word searches per query.
const MAX_WORD_SEARCHES: usize = 8;
/// Words shorter than this are not searched on their own, and only match
/// exactly.
const MIN_WORD: usize = 3;
/// Single-word searches search words cut to this many characters too, so a
/// typo after the start still finds the word.
const STEM: usize = 4;
/// Two words this similar (0-1) or more match; less counts as no match.
const MIN_SIM: f64 = 0.8;
/// A song that only single-word searches found needs this score (0-1).
const MIN_SCORE: f64 = 0.6;
/// The best song is taken without asking when no different song scores
/// within this of it.
const MARGIN: f64 = 0.05;

/// A search result with its score, 0-1.
#[derive(Debug, Clone)]
pub struct Scored {
    pub song: Song,
    pub score: f64,
}

/// The best `limit` songs for `query`, best first.
pub async fn search(subsonic: &Subsonic, query: &str, limit: usize) -> Result<Vec<Scored>> {
    let words = tokens(query);
    let mut found = subsonic.search(query, POOL).await?;
    // Navidrome's own matches, which contain every word somewhere
    let whole = found.len();
    if found.len() < limit {
        let mut seen: HashSet<String> = found.iter().map(|s| s.id.clone()).collect();
        let mut terms: Vec<String> = Vec::new();
        for w in words.iter().filter(|w| w.chars().count() >= MIN_WORD) {
            let stem: String = w.chars().take(STEM).collect();
            for t in [w.clone(), stem] {
                if !terms.contains(&t) && t != query {
                    terms.push(t);
                }
            }
        }
        terms.truncate(MAX_WORD_SEARCHES);
        let results = join_all(terms.iter().map(|t| subsonic.search(t, WORD_POOL))).await;
        for songs in results {
            for song in songs? {
                if seen.insert(song.id.clone()) {
                    found.push(song);
                }
            }
        }
    }
    Ok(rank(&words, found, whole, limit))
}

/// Score `found` against the query `words` and keep the best `limit`. The
/// first `whole` songs matched the whole query and are kept whatever their
/// score; equal scores keep their order.
fn rank(words: &[String], found: Vec<Song>, whole: usize, limit: usize) -> Vec<Scored> {
    let mut scored: Vec<Scored> = found
        .into_iter()
        .enumerate()
        .map(|(i, song)| (i, score(words, &song), song))
        .filter(|(i, score, _)| *i < whole || *score >= MIN_SCORE)
        .map(|(_, score, song)| Scored { song, score })
        .collect();
    scored.sort_by(|a, b| b.score.total_cmp(&a.score));
    scored.truncate(limit);
    scored
}

/// The song to take without asking: the best one, unless a different song
/// (not just another copy of it) scores about as well.
pub fn clear_winner(results: &[Scored]) -> Option<&Song> {
    let (best, rest) = results.split_first()?;
    match rest.iter().find(|r| !same_song(&r.song, &best.song)) {
        Some(rival) if best.score - rival.score < MARGIN => None,
        _ => Some(&best.song),
    }
}

/// The same title by the same artist, like one song on two albums.
fn same_song(a: &Song, b: &Song) -> bool {
    tokens(&a.title) == tokens(&b.title)
        && a.artist.as_deref().map(tokens) == b.artist.as_deref().map(tokens)
}

/// Lowercase alphanumeric words.
fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// How well `song` matches the query `words`, 0-1: mostly how many of the
/// words its title, artist or album has (album matches count a bit less),
/// plus a little for how much of the title the query covers, so that
/// "Song" beats "Song (Live)" for the query "song".
fn score(words: &[String], song: &Song) -> f64 {
    if words.is_empty() {
        return 0.0;
    }
    let title = tokens(&song.title);
    let artist = song.artist.as_deref().map(tokens).unwrap_or_default();
    let album = song.album.as_deref().map(tokens).unwrap_or_default();
    let mut title_hit = vec![false; title.len()];
    let mut sum = 0.0;
    for w in words {
        let mut best: f64 = 0.0;
        for (i, t) in title.iter().enumerate() {
            let s = sim(w, t);
            if s >= MIN_SIM {
                title_hit[i] = true;
            }
            best = best.max(s);
        }
        for t in &artist {
            best = best.max(sim(w, t));
        }
        for t in &album {
            best = best.max(sim(w, t) * 0.85);
        }
        if best >= MIN_SIM {
            sum += best;
        }
    }
    let coverage = sum / words.len() as f64;
    let title_coverage = match title.len() {
        0 => 0.0,
        n => title_hit.iter().filter(|h| **h).count() as f64 / n as f64,
    };
    0.8 * coverage + 0.2 * title_coverage
}

/// How similar query word `w` is to song word `t`, 0-1.
fn sim(w: &str, t: &str) -> f64 {
    if w == t {
        1.0
    } else if w.chars().count() >= MIN_WORD && t.starts_with(w) {
        0.9
    } else if w.chars().count() < STEM || t.chars().count() < STEM {
        0.0
    } else {
        strsim::jaro_winkler(w, t) * 0.95
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, artist: &str, title: &str, album: &str) -> Song {
        Song {
            id: id.into(),
            title: title.into(),
            artist: Some(artist.into()),
            album: Some(album.into()),
            duration: None,
        }
    }

    fn ranked(query: &str, songs: Vec<Song>) -> Vec<Scored> {
        rank(&tokens(query), songs, 0, 10)
    }

    #[test]
    fn forgives_typos() {
        let r = ranked(
            "bohemain rapsody",
            vec![
                song("1", "Queen", "Killer Queen", "Sheer Heart Attack"),
                song("2", "Queen", "Bohemian Rhapsody", "A Night at the Opera"),
            ],
        );
        assert_eq!(r[0].song.id, "2");
        assert!(r.len() == 1, "Killer Queen doesn't match at all");
        assert_eq!(clear_winner(&r).unwrap().id, "2");
    }

    #[test]
    fn exact_title_beats_versions() {
        let r = ranked(
            "bohemian rhapsody",
            vec![
                song("1", "Queen", "Bohemian Rhapsody (Live)", "Live Killers"),
                song("2", "Queen", "Bohemian Rhapsody", "A Night at the Opera"),
                song("3", "Queen", "Bohemian Rhapsody", "Greatest Hits"),
            ],
        );
        assert_eq!(r[0].song.id, "2");
        // copies of the song don't make it ambiguous
        assert_eq!(clear_winner(&r).unwrap().id, "2");
    }

    #[test]
    fn different_songs_are_ambiguous() {
        let r = ranked(
            "bohemian",
            vec![
                song("1", "Queen", "Bohemian Rhapsody", "A Night at the Opera"),
                song(
                    "2",
                    "The Dandy Warhols",
                    "Bohemian Like You",
                    "Thirteen Tales",
                ),
            ],
        );
        assert_eq!(r.len(), 2);
        assert!(clear_winner(&r).is_none());
    }

    #[test]
    fn artist_and_title() {
        let r = ranked(
            "queen killer",
            vec![
                song("1", "Queen", "Bohemian Rhapsody", "A Night at the Opera"),
                song("2", "Queen", "Killer Queen", "Sheer Heart Attack"),
            ],
        );
        assert_eq!(clear_winner(&r).unwrap().id, "2");
    }

    #[test]
    fn whole_query_matches_are_kept() {
        let words = tokens("zzz");
        let r = rank(&words, vec![song("1", "A", "B", "C")], 1, 10);
        assert_eq!(r.len(), 1);
        assert!(rank(&words, vec![song("1", "A", "B", "C")], 0, 10).is_empty());
    }
}
