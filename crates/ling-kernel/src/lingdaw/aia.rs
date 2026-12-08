//! LingStationX's AI text engines on LingOS (group A of the AI port): the import dialog's "Ask Qwen" instrumentation
//! (`daw_ai_*`, `daw_imp_pick`), the Writer's lists (`daw_song_genres`, `daw_lyrf_info`) and the lyrics fit (`daw_lyrf_*`,
//! `daw_lyric_*`), plus SingTTS's entry point (`daw_singer_singtts`, which needs Python on the PC and says so here).
//!
//! The model itself is the kernel's Qwen (`drivers/llm.rs`, `llm_*`; `daw_ai_available` / `daw_ai_default_model` are answered
//! there): these builtins only make the questions and read the answers, exactly as ling-daw's do (ai_import.rs, lyricfit.rs,
//! lyrics.rs, cmudict.rs, ported in `aia/` and host-tested against the desktop code), over the kernel's project model, with the
//! same stored formats (a clip's `lyric_text` / `lyric_lang`, the notes' `lyric`), so a project fitted on either side opens on
//! the other.

use alloc::string::String;
use alloc::vec::Vec;

use super::{Daw, NoteDoc};
use crate::lingrt::{boolean, list_from, mk_str, num, to_f64, to_string};

mod aiimport;
mod cmudict;
mod lyricfit;
mod lyrics;

use lyricfit::{NoteIn, Opts};

/// ling-daw songgen.rs `GENRES` (the names, in order): New AI Song's and the Writer's genre list
const SONG_GENRES: [&str; 30] = [
    "trance", "house", "deep house", "techno", "disco", "hyperpop", "trap", "hip hop", "witch house", "lofi", "ambient", "pop", "rock", "jazz", "cinematic", "orchestral", "synthwave", "drum and bass", "dubstep", "hardstyle", "dub", "garage", "reggaeton", "afrobeat", "chiptune", "folk", "acid techno", "future bass", "breakbeat", "ballad",
];

fn touch(d: &mut Daw) {
    d.dirty = true;
    d.rev += 1;
}

pub(super) fn dispatch(name: &[u8], args: &[u64], d: &mut Daw) -> Option<u64> {
    if !(name.starts_with(b"daw_lyrf_") || name.starts_with(b"daw_lyric_") || name.starts_with(b"daw_ai_") || name == b"daw_imp_pick" || name == b"daw_song_genres" || name == b"daw_singer_singtts") {
        return None;
    }
    // ling-daw api.rs `A::n` / `A::u` / `A::s`
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let u = |i: usize| n(i).max(0.0) as usize;
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let empty = || list_from(Vec::new());
    Some(match name {
        // ── the Writer / New AI Song ──
        b"daw_song_genres" => list_from(SONG_GENRES.iter().map(|g| mk_str(g)).collect()),

        // ── lyrics fit (lyricfit_api.rs) ──
        b"daw_lyrf_prepare" => mk_str(&lyricfit::prepare(&s(0))),
        b"daw_lyrf_system" => mk_str(&lyricfit::qwen_system()),
        b"daw_lyrf_prompt" => mk_str(&lyricfit::qwen_prompt(&s(0))),
        b"daw_lyrf_accept" => mk_str(&lyricfit::accept_split(&s(0), &s(1))),
        b"daw_lyrf_info" | b"daw_lyrf_apply" => {
            // (t, c, raw lyrics, options "fit:mode:loop:short:chord:gap:lang") -> [notes sung, syllables, lines, note groups, phrases,
            // chords, groups that got a syllable]; `info` only measures, `apply` stores a lyric on every note and remembers the text
            // and the options on the clip
            let apply = name == b"daw_lyrf_apply";
            let raw = s(2);
            let optstr = s(3);
            let opts = Opts::parse(&optstr).unwrap_or_default();
            let Some(clip) = d.project.tracks.get_mut(u(0)).and_then(|t| t.clips.get_mut(u(1))) else { return Some(empty()) };
            if clip.is_audio() {
                return Some(empty());
            }
            let notes = &mut clip.midi_notes;
            // "shape": the sung line is first reshaped to the words (a note per syllable, the last word held, a breath after it)
            if opts.shape && apply && !notes.is_empty() {
                let input: Vec<NoteIn> = notes.iter().map(|n| NoteIn { start: n.start, len: n.len, key: n.key }).collect();
                let shaped = lyricfit::shape(&input, &raw, &opts);
                let old = notes.clone();
                *notes = shaped
                    .iter()
                    .map(|sh| {
                        // velocity and expression from the note that was sounding there
                        let src = old.iter().filter(|n| n.start <= sh.start + 1e-6).last().or(old.first()).cloned().unwrap_or_else(|| NoteDoc::new(0.0, 1.0, sh.key, 0.8));
                        NoteDoc { start: sh.start, len: sh.len, key: sh.key, lyric: String::new(), ..src }
                    })
                    .collect();
            }
            let input: Vec<NoteIn> = notes.iter().map(|n| NoteIn { start: n.start, len: n.len, key: n.key }).collect();
            let (lyrics, info) = lyricfit::fit(&input, &raw, &opts);
            let given = lyrics.iter().filter(|l| !l.is_empty()).count();
            if apply {
                for (n, l) in notes.iter_mut().zip(lyrics) {
                    n.lyric = l;
                }
                clip.lyric_text = raw;
                clip.lyric_lang = if optstr.starts_with("fit") { optstr } else { String::from("fit") };
                touch(d);
            }
            let v = [given, info.syllables, info.lines, info.groups, info.phrases, info.chords, info.bearing];
            list_from(v.iter().map(|x| num(*x as f64)).collect())
        },

        // ── lyrics of sung instruments (api.rs) ──
        b"daw_lyric_script" => {
            // which script a lyric is written in: latin | ipa | korean | japanese | chinese (Han characters) | thai
            mk_str(match lyrics::detect(&s(0)) {
                lyrics::Lang::Ipa => "ipa",
                lyrics::Lang::Korean => "korean",
                lyrics::Lang::Japanese => "japanese",
                lyrics::Lang::Pinyin => "chinese",
                lyrics::Lang::Thai => "thai",
                _ => "latin",
            })
        },
        b"daw_lyric_ipa" => {
            // (text, lang) -> the phrase as it will be sung: per-note IPA, notes separated by spaces ("~" = tied)
            mk_str(&lyrics::parse_phrase(&s(0), lyrics::Lang::parse(&s(1))).join(" "))
        },
        b"daw_lyric_apply" => {
            // (t, c, text, lang) -> number of notes that got a lyric; notes are taken in time order
            let text = s(2);
            let lang = s(3);
            let lyr = lyrics::parse_phrase(&text, lyrics::Lang::parse(&lang));
            let Some(clip) = d.project.tracks.get_mut(u(0)).and_then(|t| t.clips.get_mut(u(1))) else { return Some(num(0.0)) };
            if clip.is_audio() {
                return Some(num(0.0));
            }
            let n = &mut clip.midi_notes;
            let mut order: Vec<usize> = (0..n.len()).collect();
            order.sort_by(|x, y| n[*x].start.partial_cmp(&n[*y].start).unwrap_or(core::cmp::Ordering::Equal));
            let mut given = 0usize;
            for (rank, idx) in order.iter().enumerate() {
                match lyr.get(rank) {
                    Some(l) => {
                        n[*idx].lyric = l.clone();
                        given += 1;
                    },
                    None => n[*idx].lyric.clear(),
                }
            }
            clip.lyric_text = text;
            clip.lyric_lang = lang;
            touch(d);
            num(given as f64)
        },
        b"daw_lyric_text" => {
            // (t, c) -> [phrase as typed, language]
            let Some(c) = d.project.tracks.get(u(0)).and_then(|t| t.clips.get(u(1))) else { return Some(empty()) };
            list_from(alloc::vec![mk_str(&c.lyric_text), mk_str(&c.lyric_lang)])
        },

        // ── SingTTS (rvc_api.rs): the PC runs the package's sing_onnx.py with Python + onnxruntime ──
        b"daw_singer_singtts" => {
            let refs: Vec<String> = s(1).split('|').map(|r| String::from(r.trim())).filter(|r| !r.is_empty() && crate::vfs::exists(&r.replace('\\', "/"))).collect();
            d.status = if refs.is_empty() {
                String::from("SingTTS: choose a voice clip (a few seconds of clean singing or speech)")
            } else {
                String::from("SingTTS: not on LingOS - it runs the package's sing_onnx.py with Python and onnxruntime, which LingOS does not have; sing this track with SingTTS on the PC (the fitted lyrics travel with the project)")
            };
            boolean(false)
        },

        // ── AI instrumentation of an imported file (ai_import.rs, import_api.rs) ──
        b"daw_ai_prompt" => {
            // path -> the question for the model: the parts, then the roles it may answer with
            let Some((file, m)) = imported(&s(0)) else { return Some(mk_str("")) };
            mk_str(&aiimport::prompt(&file, &m))
        },
        b"daw_ai_genre_prompt" => {
            // path -> the first question for the model: what genre is this?
            let Some((file, m)) = imported(&s(0)) else { return Some(mk_str("")) };
            mk_str(&aiimport::genre_prompt(&file, &m))
        },
        b"daw_ai_choose" => {
            // (path, model reply, genre, seed) -> flat [part, plugin, patch, why] for EVERY part: the model's role where it gave one,
            // a guess otherwise; the seed (0 = the first of each) rolls the Nova presets and the guessed parts
            let Some((_, m)) = imported(&s(0)) else { return Some(empty()) };
            let reply = aiimport::parse_reply(&s(1));
            let seed = if args.len() > 3 { libm::fabs(n(3)) as u64 } else { 0 };
            let c = aiimport::choose_seeded(&m, &reply, &s(2), seed);
            list_from(c.into_iter().flat_map(|c| [num(c.part as f64), mk_str(&c.plugin), mk_str(&c.patch), mk_str(&c.why)]).collect())
        },
        b"daw_imp_pick" => {
            // (path, model reply ("" = the rules), genre ("" = guessed), seed) -> [part, kind, label, value, why, role]* for every part
            let Some((_, m)) = imported(&s(0)) else { return Some(empty()) };
            let reply = aiimport::parse_reply(&s(1));
            let genre = if s(2).trim().is_empty() { String::from(aiimport::guess_genre(&m)) } else { s(2).trim().to_lowercase() };
            let c = aiimport::choose_seeded(&m, &reply, &genre, libm::fabs(n(3)) as u64);
            list_from(c.into_iter().flat_map(|c| [num(c.part as f64), mk_str(&c.plugin), mk_str(&c.patch), mk_str(&c.value), mk_str(&c.why), mk_str(&c.role)]).collect())
        },
        b"daw_ai_example" => {
            // (genre) -> [question, answer]: the club genres get a bass-music example (the roles Ling Nova plays)
            let (q, a) = aiimport::example_for(&s(0));
            list_from(alloc::vec![mk_str(&q), mk_str(&a)])
        },
        b"daw_ai_genres" => mk_str(&aiimport::GENRES.join(", ")),
        b"daw_ai_roles" => mk_str(&aiimport::ROLES.join(", ")),
        b"daw_ai_parse_genre" => mk_str(aiimport::parse_genre(&s(0)).unwrap_or("")),
        b"daw_ai_guess_genre" => match imported(&s(0)) {
            Some((_, m)) => mk_str(aiimport::guess_genre(&m)),
            None => mk_str(""),
        },
        b"daw_ai_palette" => mk_str(&aiimport::palette(&s(0))),
        b"daw_ai_style" => mk_str(&aiimport::parse_reply(&s(0)).style),
        // daw_ai_available / daw_ai_default_model: drivers/llm.rs
        _ => return None,
    })
}

/// a MIDI file as the import dialog lists its parts (the kernel's own split, `midi::parse`, so the part numbers the model answers
/// with are the dialog's), with its file name; None when it cannot be read
fn imported(path: &str) -> Option<(String, aiimport::ImportedMidi)> {
    let path = path.replace('\\', "/");
    let bytes = crate::vfs::read(&path)?;
    let song = super::midi::parse(&bytes).ok()?;
    let tracks: Vec<aiimport::ImportedTrack> = song
        .parts
        .into_iter()
        .map(|p| aiimport::ImportedTrack {
            name: p.name,
            plugin: String::new(),
            program: p.program,
            notes: p.notes.into_iter().map(|x| aiimport::Note::new(x.0, x.1, x.2, x.3)).collect(),
            samples: 0,
            sampler: false,
            percussive: false,
        })
        .collect();
    let length_beats = tracks.iter().flat_map(|t| t.notes.iter()).map(|n| n.start + n.len).fold(0.0, f64::max);
    let file = String::from(path.rsplit('/').next().unwrap_or(""));
    Some((file, aiimport::ImportedMidi { tracks, bpm: song.bpm, length_beats }))
}
