use crate::database;
use crate::wikidata::Wikidata;
use axum::http::StatusCode;
use futures::future::{BoxFuture, FutureExt, join_all};
use moka::sync::Cache as MokaCache;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use wikimisc::mysql_async::{from_row, prelude::Queryable};
use wikimisc::wikibase::Statement;

// Bit flags describing which Wikidata "name" classes an item is an instance of.
const MALE: u8 = 1; // Q12308941 male given name
const FEMALE: u8 = 2; // Q11879590 female given name
const UNISEX: u8 = 4; // Q3409032 unisex given name
const GIVEN: u8 = 8; // Q202444 (generic) given name
const FAMILY: u8 = 16; // Q101352 family name
/// Any class that makes an item a given name (regardless of gender).
const GIVEN_NAME_MASK: u8 = MALE | FEMALE | UNISEX | GIVEN;

// Wikidata Q-ids used for queries and statement values.
const Q_MALE_NAME: &str = "Q12308941";
const Q_FEMALE_NAME: &str = "Q11879590";
const Q_UNISEX_NAME: &str = "Q3409032";
const Q_GIVEN_NAME: &str = "Q202444";
const Q_FAMILY_NAME: &str = "Q101352";
const Q_MALE_GENDER: &str = "Q6581097";
const Q_FEMALE_GENDER: &str = "Q6581072";

/// Each name class and its [`NameHit::classes`] bit.
const NAME_CLASSES: [(u8, &str); 5] = [
    (MALE, Q_MALE_NAME),
    (FEMALE, Q_FEMALE_NAME),
    (UNISEX, Q_UNISEX_NAME),
    (GIVEN, Q_GIVEN_NAME),
    (FAMILY, Q_FAMILY_NAME),
];

/// A single Wikidata name item matched for a name token.
#[derive(Clone, Debug)]
struct NameHit {
    /// The item Q-id, e.g. `Q564172`.
    qid: String,
    /// Bit set of the name classes (see [`MALE`] etc.) this item belongs to.
    classes: u8,
    /// `true` if the token matched the item's label, `false` if only an alias.
    from_label: bool,
}

/// Maps the gender/family-name class Q-id to its [`NameHit::classes`] bit.
fn class_bit(qid: &str) -> u8 {
    NAME_CLASSES
        .iter()
        .find(|(_, class)| *class == qid)
        .map_or(0, |(bit, _)| *bit)
}

/// Internal result type from `db_lookup` / `api_lookup` — a `HashMap` is
/// the natural return type before inserting into the shared cache. Keys are
/// the lowercased name tokens (see [`Person::token_query`]).
type NameHitMap = HashMap<String, Vec<NameHit>>;

/// At most this many distinct tokens are looked up per request. A real name
/// has a handful; a much longer one is abuse, and every token becomes a
/// placeholder in the term-store query.
const MAX_LOOKUP_TOKENS: usize = 20;

/// One name token to look up: the case-insensitive key shared by the cache
/// and the result, and the spellings to try in the term store, whose term
/// text matches case-sensitively.
#[derive(Clone, Debug)]
struct TokenQuery {
    key: String,
    spellings: Vec<String>,
}

/// Process-wide cache mapping a name token (as queried) to its matched items.
/// This avoids re-querying the database for names seen in earlier requests.
/// Uses moka for TTL-based eviction and a size cap.
type NameHitCache = MokaCache<String, Vec<NameHit>>;
static NAME_CACHE: LazyLock<NameHitCache> = LazyLock::new(|| {
    MokaCache::builder()
        .max_capacity(10_000)
        .time_to_live(Duration::from_secs(3600))
        .build()
});

/// Tokens waiting for the next shared lookup round, with the requests
/// waiting for them.
#[derive(Default)]
struct Batch {
    tokens: Vec<TokenQuery>,
    keys: HashSet<String>,
    waiters: Vec<oneshot::Sender<Arc<NameHitMap>>>,
    scheduled: bool,
}

/// Cache misses of all in-flight requests form one round. A burst of names,
/// even different ones, then costs a handful of database queries instead of
/// a few per request, which keeps the small connection pool (and the
/// replicas) from becoming the bottleneck.
static BATCH: LazyLock<Mutex<Batch>> = LazyLock::new(|| Mutex::new(Batch::default()));

/// How long requests may join a round before it runs. The lookup itself takes
/// far longer, so this barely delays a single request, but a simultaneous
/// burst shares one round.
const BATCH_WINDOW: Duration = Duration::from_millis(5);

/// Adds `tokens` to the next lookup round and returns the result receiver.
/// `run` performs the round's lookup; only the request that scheduled the
/// round uses it, the others just add their tokens.
fn submit_lookup(
    tokens: &[TokenQuery],
    run: impl FnOnce(Vec<TokenQuery>) -> BoxFuture<'static, NameHitMap> + Send + 'static,
) -> oneshot::Receiver<Arc<NameHitMap>> {
    let (sender, receiver) = oneshot::channel();
    let mut pending = BATCH.lock().expect("name lookup batch lock poisoned");
    for token in tokens {
        if pending.keys.insert(token.key.clone()) {
            pending.tokens.push(token.clone());
        }
    }
    pending.waiters.push(sender);
    if !pending.scheduled {
        pending.scheduled = true;
        tokio::spawn(async move {
            // Let requests that arrive at the same time join this round.
            tokio::time::sleep(BATCH_WINDOW).await;
            let (round, waiters) = {
                let mut next = BATCH.lock().expect("name lookup batch lock poisoned");
                // Tokens arriving from now on form the next round.
                next.scheduled = false;
                next.keys.clear();
                (
                    std::mem::take(&mut next.tokens),
                    std::mem::take(&mut next.waiters),
                )
            };
            let hits = Arc::new(run(round).await);
            for waiter in waiters {
                let _ = waiter.send(hits.clone());
            }
        });
    }
    receiver
}

/// Nobiliary particles / surname prefixes (German "von", Dutch "van der",
/// French/Spanish "de la", Italian "di"/"della", Arabic "al"/"bin", Celtic
/// "mac"/"o'", etc.). When one of these precedes the final surname word it is
/// part of the family name, not a given name. Matched case-insensitively.
static SURNAME_PARTICLES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        // German / Austrian / Swiss
        "von", "vom", "zu", "zum", "zur", "der", "dem", "den", "und",
        // Dutch / Flemish (tussenvoegsel)
        "van", "ter", "ten", "te", "op", "'t", // French
        "de", "du", "des", "la", "le", "les", "d'", // Italian
        "di", "da", "del", "dello", "della", "dei", "degli", "delle", "dal", "dalla", "dalle",
        "lo", "li", "de'", // Spanish / Portuguese / Galician
        "las", "los", "do", "dos", "das", // Arabic / Persian
        "al", "el", "bin", "ben", "ibn", "abu", "abd", "bint", "abdel", "abdul",
        // Hebrew
        "bar", "ha", // Irish / Scottish / Welsh
        "mac", "mc", "o'", "ó", "ní", "nic", "ua", "ap", "ab", // Scandinavian
        "af", "av",
    ]
    .into_iter()
    .collect()
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Person;

impl Person {
    pub async fn name_gender(name: &str) -> Result<Vec<Statement>, StatusCode> {
        let tokens: Vec<&str> = name.split_whitespace().collect();
        if tokens.is_empty() {
            return Ok(vec![]);
        }
        let (first_names, surname_words) = Self::split_name(&tokens);
        let surname_full = surname_words.join(" ");
        // The final word of the surname, used as a fallback family-name lookup
        // when the full phrase (incl. particle) has no family-name item.
        let surname_core = surname_words
            .last()
            .copied()
            .unwrap_or_default()
            .to_string();

        let mut all_tokens: Vec<&str> = first_names.clone();
        all_tokens.push(surname_full.as_str());
        if surname_core != surname_full {
            all_tokens.push(surname_core.as_str());
        }
        let lookup = Self::gather_hits(&all_tokens).await;

        Ok(Self::resolve(
            &first_names,
            &surname_full,
            &surname_core,
            &lookup,
        ))
    }

    /// Split a whitespace-tokenized name into given names and surname words.
    /// The surname is the trailing run that starts at the earliest nobiliary
    /// particle directly preceding the final word, so `Otto von Bismarck`
    /// yields given name `Otto` and surname `von Bismarck`. Particles never
    /// end up among the given names.
    fn split_name<'a>(tokens: &[&'a str]) -> (Vec<&'a str>, Vec<&'a str>) {
        // The last token is always part of the surname.
        let mut start = tokens.len().saturating_sub(1);
        while start > 0 && SURNAME_PARTICLES.contains(tokens[start - 1].to_lowercase().as_str()) {
            start -= 1;
        }
        (tokens[..start].to_vec(), tokens[start..].to_vec())
    }

    /// Look up all the given tokens, returning a map keyed by the lowercased
    /// token. Results are served from (and stored in) the process cache; cache
    /// misses are fetched from the Toolforge DB, falling back to the Wikidata
    /// API when no DB connection is available.
    async fn gather_hits(tokens: &[&str]) -> NameHitMap {
        let (mut result, misses) = Self::cached(Self::token_queries(tokens));
        if misses.is_empty() {
            return result;
        }

        // Cache misses of concurrent requests share a lookup round, so a
        // burst of names costs a handful of queries rather than a few per
        // request.
        let receiver = submit_lookup(&misses, |round| {
            async move { Self::lookup(&round).await }.boxed()
        });
        let fetched = match receiver.await {
            Ok(fetched) => fetched,
            // The round ended without an answer (it panicked); do the lookup
            // here rather than fail the request.
            Err(_) => Arc::new(Self::lookup(&misses).await),
        };
        for query in &misses {
            let hits = fetched.get(&query.key).cloned().unwrap_or_default();
            result.insert(query.key.clone(), hits);
        }
        result
    }

    /// Splits `queries` into the cached hits by token key and the remaining
    /// cache misses.
    fn cached(queries: impl IntoIterator<Item = TokenQuery>) -> (NameHitMap, Vec<TokenQuery>) {
        let mut result = NameHitMap::new();
        let mut misses = Vec::new();
        for query in queries {
            match NAME_CACHE.get(query.key.as_str()) {
                Some(hits) => {
                    result.insert(query.key, hits);
                }
                None => misses.push(query),
            }
        }
        (result, misses)
    }

    /// Fetch and cache the hits for `tokens`, which are not in the cache yet.
    async fn lookup(tokens: &[TokenQuery]) -> NameHitMap {
        // Another round may have looked these up in the meantime.
        let (mut result, misses) = Self::cached(tokens.iter().cloned());
        if misses.is_empty() {
            return result;
        }

        // Prefer the database; fall back to the API. The database either
        // worked for every token or not at all; the API reports per token
        // whether every request succeeded. Only cache results we are
        // confident about, so a transient failure does not poison the cache
        // with spurious negatives.
        let (fetched, cacheable) = match Self::db_lookup(&misses).await {
            Ok(map) => (map, None),
            Err(_) => {
                tracing::warn!("name lookup failed, falling back to the Wikidata API");
                let (map, cacheable) = Self::api_lookup(&misses).await;
                (map, Some(cacheable))
            }
        };

        for query in &misses {
            let hits = fetched.get(&query.key).cloned().unwrap_or_default();
            let cache = cacheable
                .as_ref()
                .is_none_or(|cacheable| cacheable.contains(&query.key));
            if cache {
                NAME_CACHE.insert(query.key.clone(), hits.clone());
            }
            result.insert(query.key.clone(), hits);
        }
        result
    }

    /// Deduplicated [`TokenQuery`]s for `tokens`, in order, capped at
    /// [`MAX_LOOKUP_TOKENS`].
    fn token_queries(tokens: &[&str]) -> Vec<TokenQuery> {
        let mut queries = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for &token in tokens {
            if queries.len() >= MAX_LOOKUP_TOKENS {
                break;
            }
            let query = Self::token_query(token);
            if seen.insert(query.key.clone()) {
                queries.push(query);
            }
        }
        queries
    }

    /// The lookup for one token. Wikidata's term store matches text
    /// case-sensitively, so the spellings include the forms a name is likely
    /// written in; they are queried together. The key is lowercased, so
    /// differently-cased requests share a cache entry and a result.
    fn token_query(token: &str) -> TokenQuery {
        let lower = token.to_lowercase();
        // Labels are usually title-cased, nobiliary particles excepted.
        let title = lower
            .split(' ')
            .map(|word| {
                if SURNAME_PARTICLES.contains(word) {
                    word.to_string()
                } else {
                    Self::capitalize(word)
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let mut spellings = vec![token.to_string(), lower.clone()];
        for spelling in [title, Self::capitalize(token), Self::capitalize(&lower)] {
            if !spellings.contains(&spelling) {
                spellings.push(spelling);
            }
        }
        TokenQuery {
            key: lower,
            spellings,
        }
    }

    /// `text` with its first character uppercased.
    fn capitalize(text: &str) -> String {
        let mut chars = text.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().chain(chars).collect(),
            None => String::new(),
        }
    }

    /// Fetch name items for `tokens` directly from the Toolforge replicas.
    /// Two sequential queries are needed because the term store and the
    /// Wikidata replica run on different `MySQL` servers, making a
    /// cross-server SQL JOIN impossible. The second query only
    /// sends the Q-IDs discovered in the first round, so data transfer is
    /// already minimised.
    async fn db_lookup(tokens: &[TokenQuery]) -> anyhow::Result<NameHitMap> {
        // The term store returns the text it matched, which is one of our
        // spellings; this maps it back to the token it belongs to.
        let mut key_for: HashMap<&str, &str> = HashMap::new();
        let mut spellings: Vec<&str> = Vec::new();
        for token in tokens {
            for spelling in &token.spellings {
                if key_for.insert(spelling, &token.key).is_none() {
                    spellings.push(spelling);
                }
            }
        }

        // Step 1: term store — items whose label (type 1) or alias (type 3)
        // equals one of the spellings.
        let placeholders = database::placeholders(spellings.len());
        let sql = format!(
            r#"SELECT `wbx_text`, `wbit_item_id`, `wbtl_type_id`
                FROM `wbt_text`, `wbt_text_in_lang`, `wbt_term_in_lang`, `wbt_item_terms`
                WHERE `wbx_text` IN ({placeholders})
                AND `wbxl_text_id` = `wbx_id`
                AND `wbtl_text_in_lang_id` = `wbxl_id`
                AND `wbit_term_in_lang_id` = `wbtl_id`
                AND `wbtl_type_id` IN (1, 3)"#
        );
        let mut conn = database::termstore().await?;
        let rows: Vec<(Vec<u8>, u64, u32)> = conn
            .exec_iter(sql, spellings)
            .await?
            .map_and_drop(from_row::<(Vec<u8>, u64, u32)>)
            .await?;
        drop(conn);
        if rows.is_empty() {
            return Ok(HashMap::new());
        }

        // Step 2: Wikidata — which of the candidate items are an instance of a
        // gender / given-name / family-name class. `STRAIGHT_JOIN` keeps the
        // join order fixed: the candidates first, then their links. Left to
        // choose, the optimiser can start from the five class items, whose
        // links cover most of the database, and the query gets several times
        // slower the more candidates there are.
        let qids: Vec<String> = {
            let mut set: HashSet<u64> = HashSet::new();
            for (_, item_id, _) in &rows {
                set.insert(*item_id);
            }
            set.into_iter().map(|id| format!("Q{id}")).collect()
        };
        let qid_placeholders = database::placeholders(qids.len());
        let class_sql = format!(
            r#"SELECT `p`.`page_title`, `lt`.`lt_title`
                FROM `page` `p`
                STRAIGHT_JOIN `pagelinks` `pl` ON `pl`.`pl_from` = `p`.`page_id`
                JOIN `linktarget` `lt` ON `lt`.`lt_id` = `pl`.`pl_target_id`
                WHERE `p`.`page_title` IN ({qid_placeholders})
                AND `p`.`page_namespace` = 0
                AND `lt`.`lt_namespace` = 0
                AND `lt`.`lt_title` IN ('{Q_MALE_NAME}', '{Q_FEMALE_NAME}', '{Q_UNISEX_NAME}', '{Q_GIVEN_NAME}', '{Q_FAMILY_NAME}')"#
        );
        let mut wd_conn = database::wikidata().await?;
        let class_rows: Vec<(String, String)> = wd_conn
            .exec_iter(class_sql, qids)
            .await?
            .map_and_drop(from_row::<(String, String)>)
            .await?;
        drop(wd_conn);

        let mut qid_classes: HashMap<String, u8> = HashMap::new();
        for (qid, class) in class_rows {
            *qid_classes.entry(qid).or_insert(0) |= class_bit(&class);
        }

        // Assemble hits per token, keeping only items that are actually names.
        let mut out: NameHitMap = HashMap::new();
        for (text, item_id, type_id) in rows {
            let qid = format!("Q{item_id}");
            let classes = match qid_classes.get(&qid) {
                Some(classes) => *classes,
                None => continue,
            };
            let text = String::from_utf8_lossy(&text);
            let Some(&key) = key_for.get(text.as_ref()) else {
                continue;
            };
            let is_label = type_id == 1;
            let entry = out.entry(key.to_string()).or_default();
            if let Some(hit) = entry.iter_mut().find(|hit| hit.qid == qid) {
                hit.classes |= classes;
                hit.from_label = hit.from_label || is_label;
            } else {
                entry.push(NameHit {
                    qid,
                    classes,
                    from_label: is_label,
                });
            }
        }
        Ok(out)
    }

    /// Fallback lookup via the Wikidata API/SPARQL, used when the DB lookup
    /// failed. One search per class per token, run concurrently.
    ///
    /// Returns the hits per token, and the tokens whose lookup fully
    /// succeeded: only those may be cached. Caching the others would turn a
    /// failed request into a spurious "no such name" for an hour.
    async fn api_lookup(tokens: &[TokenQuery]) -> (NameHitMap, HashSet<String>) {
        let results = join_all(
            tokens
                .iter()
                .map(|token| Self::api_lookup_token(&token.key)),
        )
        .await;
        let mut hits = NameHitMap::new();
        let mut cacheable = HashSet::new();
        for (token, result) in tokens.iter().zip(results) {
            match result {
                Some(token_hits) => {
                    cacheable.insert(token.key.clone());
                    hits.insert(token.key.clone(), token_hits);
                }
                None => {
                    hits.insert(token.key.clone(), Vec::new());
                }
            }
        }
        (hits, cacheable)
    }

    /// The name items for one token, or `None` if a request failed.
    async fn api_lookup_token(token: &str) -> Option<Vec<NameHit>> {
        let futures = NAME_CLASSES.iter().map(|(bit, class)| async move {
            Wikidata::search_names_by_class(token, class)
                .await
                .ok()
                .map(|items| (*bit, items))
        });
        let results = join_all(futures).await;
        let mut by_qid: HashMap<String, u8> = HashMap::new();
        for result in results {
            let (bit, items) = result?;
            for qid in items {
                *by_qid.entry(qid.to_string()).or_insert(0) |= bit;
            }
        }
        Some(
            by_qid
                .into_iter()
                .map(|(qid, class_set)| NameHit {
                    qid,
                    classes: class_set,
                    // The API path matches on the item's label.
                    from_label: true,
                })
                .collect(),
        )
    }

    /// Turn the looked-up name items into statements: family name (P734),
    /// gender (P21), and given names (P735).
    fn resolve(
        first_names: &[&str],
        surname_full: &str,
        surname_core: &str,
        lookup: &NameHitMap,
    ) -> Vec<Statement> {
        let empty: Vec<NameHit> = Vec::new();
        // The lookup is keyed by the lowercased token; see `token_query`.
        let get = |token: &str| {
            lookup
                .get(&token.to_lowercase())
                .unwrap_or(&empty)
                .as_slice()
        };

        // Gender is decided by position: the first given name that yields a
        // confident vote wins. Later (middle) names only get a say when every
        // earlier name was inconclusive. This reflects how cross-gender names
        // are used — "Maria" alone is female, but as a middle name it does not
        // override a leading male name ("Rainer Maria Rilke" is male).
        let resolved_gender = first_names
            .iter()
            .find_map(|token| Self::token_vote(get(token)))
            .map(|is_male| {
                if is_male {
                    Q_MALE_GENDER
                } else {
                    Q_FEMALE_GENDER
                }
            });

        let mut statements = Vec::new();

        // Family name (P734) — only when there is a single unambiguous match.
        // Prefer the full surname phrase including any particle ("van
        // Beethoven"); fall back to the bare final word ("Beethoven").
        let family_qids = {
            let full = Self::family_qids(get(surname_full));
            if full.is_empty() && surname_core != surname_full {
                Self::family_qids(get(surname_core))
            } else {
                full
            }
        };
        if let [qid] = family_qids.as_slice() {
            statements.push(Self::name_statement("P734", qid));
        }

        // Gender (P21).
        if let Some(gender) = resolved_gender {
            statements.push(Self::gender_statement(gender));
        }

        // Given names (P735) — at most one per token, de-duplicated.
        let mut used: HashSet<String> = HashSet::new();
        for token in first_names {
            let pool = Self::class_pool(get(token), GIVEN_NAME_MASK);
            let Some(hit) = Self::choose_given_name(&pool, resolved_gender) else {
                continue;
            };
            if used.insert(hit.qid.clone()) {
                statements.push(Self::name_statement("P735", &hit.qid));
            }
        }

        statements
    }

    /// Distinct, sorted family-name (P734) item Q-ids matched for a token.
    fn family_qids(hits: &[NameHit]) -> Vec<String> {
        let mut qids: Vec<String> = Self::class_pool(hits, FAMILY)
            .iter()
            .map(|hit| hit.qid.clone())
            .collect();
        qids.sort_unstable();
        qids.dedup();
        qids
    }

    /// The hits for a token that match `class_mask`, preferring label matches
    /// over alias matches when any label match exists.
    fn class_pool(hits: &[NameHit], class_mask: u8) -> Vec<&NameHit> {
        let matching: Vec<&NameHit> = hits
            .iter()
            .filter(|hit| hit.classes & class_mask != 0)
            .collect();
        let labels: Vec<&NameHit> = matching
            .iter()
            .copied()
            .filter(|hit| hit.from_label)
            .collect();
        if labels.is_empty() { matching } else { labels }
    }

    /// The gender vote for a single given-name token: `Some(true)` male,
    /// `Some(false)` female, `None` if unknown or genuinely either-gender.
    ///
    /// Many names are recorded as a given name for both sexes (e.g. "Maria" is
    /// overwhelmingly female but is also a male middle name). We therefore look
    /// at how many distinct given-name items exist for each sex and require one
    /// to clearly dominate (at least twice as many) before deciding. A name
    /// explicitly tagged as a *unisex* given name always abstains.
    fn token_vote(hits: &[NameHit]) -> Option<bool> {
        let pool = Self::class_pool(hits, GIVEN_NAME_MASK);
        let mut male = 0_usize;
        let mut female = 0_usize;
        for hit in &pool {
            if hit.classes & UNISEX != 0 {
                return None; // explicitly unisex → genuinely either gender
            }
            if hit.classes & MALE != 0 {
                male += 1;
            }
            if hit.classes & FEMALE != 0 {
                female += 1;
            }
        }
        match (male, female) {
            (0, 0) => None,
            (_, 0) => Some(true),
            (0, _) => Some(false),
            (m, f) if m >= 2 * f => Some(true),
            (m, f) if f >= 2 * m => Some(false),
            _ => None, // too close to call
        }
    }

    /// Pick the given-name item to record for a token. When a gender was
    /// resolved, prefer the item of that gender; otherwise only record a name
    /// when it is unambiguous (a single candidate item).
    fn choose_given_name<'a>(pool: &[&'a NameHit], resolved: Option<&str>) -> Option<&'a NameHit> {
        let gender_bit = match resolved {
            Some(Q_MALE_GENDER) => MALE,
            Some(Q_FEMALE_GENDER) => FEMALE,
            _ => 0,
        };
        let preferred = if gender_bit == 0 {
            None
        } else {
            pool.iter()
                .copied()
                .filter(|hit| hit.classes & gender_bit != 0)
                .min_by(|a, b| a.qid.cmp(&b.qid))
        };
        if let Some(hit) = preferred {
            return Some(hit);
        }
        // Fall through: the resolved gender has no matching item for this
        // token (e.g. a middle name of the other gender); still record it
        // when there is a single unambiguous candidate.
        let mut qids = pool.iter().map(|hit| hit.qid.as_str());
        let qid = qids.next()?;
        qids.all(|other| other == qid).then_some(pool[0])
    }

    fn gender_statement(gender: &str) -> Statement {
        Wikidata::inferred_statement("P21", gender, "Q69652498") // inferred from person's given name
    }

    /// Build a name statement (`P734` family name or `P735` given name).
    fn name_statement(property: &str, qid: &str) -> Statement {
        Wikidata::inferred_statement(property, qid, "Q97033143") // inferred from person's full name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Mutex;

    /// Serializes the live-network tests, which share small connection pools
    /// and query the Wikidata API.
    static NET_TEST_LOCK: Mutex<()> = Mutex::const_new(());

    /// Helper: extract the item value (Q-id) from a statement's main snak
    fn snak_item_value(statement: &Statement) -> Option<String> {
        let dv = statement.main_snak().data_value().as_ref()?;
        if let wikimisc::wikibase::Value::Entity(ev) = dv.value() {
            Some(ev.id().to_string())
        } else {
            None
        }
    }

    fn property_values(statements: &[Statement], property: &str) -> Vec<String> {
        statements
            .iter()
            .filter(|s| s.main_snak().property() == property)
            .filter_map(snak_item_value)
            .collect()
    }

    fn hit(qid: &str, classes: u8, from_label: bool) -> NameHit {
        NameHit {
            qid: qid.to_string(),
            classes,
            from_label,
        }
    }

    #[test]
    #[ignore]
    fn test_name_gender_male() {
        database::block_on(async {
            let _guard = NET_TEST_LOCK.lock().await;
            // "Heinrich Magnus Manske" — male given names + last name + gender.
            let results = Person::name_gender("Heinrich Magnus Manske").await.unwrap();
            if results.is_empty() {
                return; // No DB and no API connectivity; cannot test offline.
            }
            // Gender should be male.
            assert_eq!(
                property_values(&results, "P21"),
                vec!["Q6581097".to_string()],
                "expected exactly one male gender statement"
            );
            // Given names should be present.
            assert!(
                !property_values(&results, "P735").is_empty(),
                "expected at least one given name statement"
            );
        });
    }

    /// `name_gender` falls back to the API when the databases fail, so the
    /// database lookup gets a test of its own.
    #[test]
    #[ignore = "needs the databases, see run_live_tests.sh"]
    fn test_db_lookup() {
        database::block_on(async {
            let query = Person::token_query("Heinrich");
            let hits = Person::db_lookup(&[query]).await.unwrap();
            assert!(
                hits["heinrich"].iter().any(|hit| hit.classes & MALE != 0),
                "{hits:?}"
            );
        });
    }

    /// A name token written differently still finds the same term-store
    /// text; the term store's `wbx_text` is case-sensitive.
    #[test]
    fn test_token_query_spellings() {
        for token in ["Leonhard", "leonhard", "LEONHARD"] {
            let query = Person::token_query(token);
            assert_eq!(query.key, "leonhard");
            assert!(
                query.spellings.iter().any(|s| s == "Leonhard"),
                "{token}: {:?}",
                query.spellings
            );
        }
        // Nobiliary particles stay lowercase in a title-cased surname.
        let query = Person::token_query("von oheimb");
        assert_eq!(query.key, "von oheimb");
        assert!(
            query.spellings.iter().any(|s| s == "von Oheimb"),
            "{:?}",
            query.spellings
        );
    }

    #[test]
    fn test_token_queries_deduplicate() {
        let queries = Person::token_queries(&["Leonhard", "leonhard", "Philipp"]);
        assert_eq!(
            queries.iter().map(|q| q.key.as_str()).collect::<Vec<_>>(),
            vec!["leonhard", "philipp"]
        );
    }

    #[test]
    fn test_resolve_is_case_insensitive() {
        let hit = NameHit {
            qid: "Q18226374".to_string(),
            classes: MALE,
            from_label: true,
        };
        let lookup = HashMap::from([("leonhard".to_string(), vec![hit])]);
        let statements = Person::resolve(&["Leonhard"], "oheimb", "oheimb", &lookup);
        assert_eq!(
            property_values(&statements, "P21"),
            vec!["Q6581097".to_string()]
        );
        assert_eq!(
            property_values(&statements, "P735"),
            vec!["Q18226374".to_string()]
        );
    }

    /// Concurrent requests split a burst's cache misses into one lookup
    /// round, so different names do not each start their own queries.
    #[tokio::test]
    async fn test_bursts_share_one_round() {
        use futures::future::FutureExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let finder = |counter: Arc<AtomicUsize>| {
            move |tokens: Vec<TokenQuery>| {
                counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    tokens
                        .into_iter()
                        .map(|query| (query.key, Vec::new()))
                        .collect::<NameHitMap>()
                }
                .boxed()
            }
        };

        let first = submit_lookup(
            &[Person::token_query("Bursttestone")],
            finder(calls.clone()),
        );
        let second = submit_lookup(
            &[Person::token_query("Bursttesttwo")],
            finder(calls.clone()),
        );
        let first = first.await.unwrap();
        let second = second.await.unwrap();
        assert!(first.contains_key("bursttestone") && first.contains_key("bursttesttwo"));
        assert!(
            Arc::ptr_eq(&first, &second),
            "both requests share one round"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the lookup must run once");
    }

    #[test]
    #[ignore]
    fn test_name_gender_female() {
        database::block_on(async {
            let _guard = NET_TEST_LOCK.lock().await;
            // "Elisabeth Manske" — a clearly female first name.
            let results = Person::name_gender("Elisabeth Manske").await.unwrap();
            if results.is_empty() {
                return;
            }
            assert_eq!(
                property_values(&results, "P21"),
                vec!["Q6581072".to_string()],
                "expected exactly one female gender statement"
            );
        });
    }

    #[test]
    #[ignore]
    fn test_name_gender_case_insensitive() {
        database::block_on(async {
            let _guard = NET_TEST_LOCK.lock().await;
            let lower = Person::name_gender("leonhard philipp von oheimb")
                .await
                .unwrap();
            if lower.is_empty() {
                return;
            }
            assert_eq!(
                property_values(&lower, "P21"),
                vec!["Q6581097".to_string()],
                "a lowercased name should still be detected as male"
            );
        });
    }

    fn split(name: &str) -> (Vec<&str>, String) {
        let tokens: Vec<&str> = name.split_whitespace().collect();
        let (first, surname) = Person::split_name(&tokens);
        (first, surname.join(" "))
    }

    #[test]
    fn test_split_name_plain() {
        assert_eq!(
            split("Heinrich Magnus Manske"),
            (vec!["Heinrich", "Magnus"], "Manske".to_string())
        );
    }

    #[test]
    fn test_split_name_single_word() {
        assert_eq!(split("Manske"), (Vec::<&str>::new(), "Manske".to_string()));
    }

    #[test]
    fn test_split_name_particles() {
        // Particles must join the surname and never appear among given names.
        assert_eq!(
            split("Otto von Bismarck"),
            (vec!["Otto"], "von Bismarck".to_string())
        );
        assert_eq!(
            split("Ludwig van Beethoven"),
            (vec!["Ludwig"], "van Beethoven".to_string())
        );
        assert_eq!(
            split("Charles de Gaulle"),
            (vec!["Charles"], "de Gaulle".to_string())
        );
        assert_eq!(
            split("Leonardo da Vinci"),
            (vec!["Leonardo"], "da Vinci".to_string())
        );
    }

    #[test]
    fn test_split_name_multi_word_particles() {
        assert_eq!(
            split("Ursula von der Leyen"),
            (vec!["Ursula"], "von der Leyen".to_string())
        );
        assert_eq!(
            split("Stephanie von und zu Guttenberg"),
            (vec!["Stephanie"], "von und zu Guttenberg".to_string())
        );
    }

    #[test]
    fn test_split_name_case_insensitive_and_no_given_name() {
        // Mixed-case particle still recognised.
        assert_eq!(
            split("Otto Von Bismarck"),
            (vec!["Otto"], "Von Bismarck".to_string())
        );
        // Leading particle with no given name.
        assert_eq!(
            split("von Bismarck"),
            (Vec::<&str>::new(), "von Bismarck".to_string())
        );
    }

    #[test]
    #[ignore]
    fn test_name_gender_particle_surname() {
        database::block_on(async {
            let _guard = NET_TEST_LOCK.lock().await;
            // "Ludwig van Beethoven" — male, and "van" must not be a given name.
            let results = Person::name_gender("Ludwig van Beethoven").await.unwrap();
            if results.is_empty() {
                return;
            }
            assert_eq!(
                property_values(&results, "P21"),
                vec!["Q6581097".to_string()],
                "expected male gender"
            );
            // No given-name statement should be the particle's item; at most one
            // given name ("Ludwig") is expected.
            assert!(
                property_values(&results, "P735").len() <= 1,
                "particle should not produce extra given-name statements"
            );
        });
    }

    #[test]
    #[ignore]
    fn test_name_gender_cross_gender_middle_name() {
        database::block_on(async {
            let _guard = NET_TEST_LOCK.lock().await;
            // "Rainer Maria Rilke" — "Maria" is also a male given name, but as a
            // middle name it must not neutralize the leading male name "Rainer".
            let results = Person::name_gender("Rainer Maria Rilke").await.unwrap();
            if results.is_empty() {
                return;
            }
            assert_eq!(
                property_values(&results, "P21"),
                vec!["Q6581097".to_string()],
                "leading male given name should decide the gender"
            );
        });
    }

    #[tokio::test]
    async fn test_name_gender_empty() {
        // Empty string: no name parts at all.
        let results = Person::name_gender("").await.unwrap();
        assert!(
            results.is_empty(),
            "empty name should produce no statements"
        );
    }

    #[test]
    #[ignore]
    fn test_name_gender_single_word() {
        database::block_on(async {
            let _guard = NET_TEST_LOCK.lock().await;
            // Single word is treated as last name only, no first names → no gender.
            let results = Person::name_gender("Manske").await.unwrap();
            assert!(
                property_values(&results, "P21").is_empty(),
                "single-word name should not produce a gender statement"
            );
        });
    }

    #[test]
    #[ignore]
    fn test_name_gender_references() {
        database::block_on(async {
            let _guard = NET_TEST_LOCK.lock().await;
            // Every statement must carry a reference containing the infernal snak (P887).
            let results = Person::name_gender("Heinrich Manske").await.unwrap();
            if results.is_empty() {
                return;
            }
            for statement in &results {
                let refs = statement.references();
                assert!(!refs.is_empty(), "every statement should have a reference");
                let has_infernal = refs
                    .iter()
                    .any(|r| r.snaks().iter().any(|sn| sn.property() == "P887"));
                assert!(has_infernal, "every reference should contain P887");
            }
        });
    }

    #[test]
    #[ignore]
    fn test_name_gender_consistent_calls() {
        database::block_on(async {
            let _guard = NET_TEST_LOCK.lock().await;
            // Calling twice with the same input should yield the same result.
            let r1 = Person::name_gender("Heinrich Manske").await.unwrap();
            let r2 = Person::name_gender("Heinrich Manske").await.unwrap();
            assert_eq!(r1.len(), r2.len(), "repeated calls should match");
            for (a, b) in r1.iter().zip(r2.iter()) {
                assert_eq!(a.main_snak().property(), b.main_snak().property());
                assert_eq!(snak_item_value(a), snak_item_value(b));
            }
        });
    }

    #[test]
    fn test_capitalize() {
        assert_eq!(Person::capitalize("manske"), "Manske");
        assert_eq!(Person::capitalize("Manske"), "Manske");
        assert_eq!(Person::capitalize(""), "");
        assert_eq!(Person::capitalize("óscar"), "Óscar");
    }

    #[test]
    fn test_token_queries_cap() {
        let tokens: Vec<String> = (0..25).map(|i| format!("Token{i}")).collect();
        let refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
        let queries = Person::token_queries(&refs);
        assert_eq!(queries.len(), MAX_LOOKUP_TOKENS);
        assert_eq!(queries.first().unwrap().key, "token0");
        assert_eq!(queries.last().unwrap().key, "token19");
    }

    #[test]
    fn test_class_pool_prefers_label_matches() {
        let label = hit("Q1", MALE, true);
        let alias = hit("Q2", MALE, false);
        let hits = [alias.clone(), label, hit("Q3", FAMILY, true)];

        let pool = Person::class_pool(&hits, GIVEN_NAME_MASK);
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].qid, "Q1", "label matches win over aliases");

        let aliases = [alias];
        let alias_pool = Person::class_pool(&aliases, GIVEN_NAME_MASK);
        assert_eq!(alias_pool.len(), 1);
        assert_eq!(
            alias_pool[0].qid, "Q2",
            "aliases are used without label matches"
        );

        assert!(
            Person::class_pool(&[hit("Q9", FAMILY, true)], GIVEN_NAME_MASK).is_empty(),
            "other classes are excluded"
        );
    }

    #[test]
    fn test_token_vote() {
        let hits = |items: &[(&str, u8)]| -> Vec<NameHit> {
            items
                .iter()
                .map(|(qid, classes)| hit(qid, *classes, true))
                .collect()
        };
        assert_eq!(Person::token_vote(&hits(&[("Q1", MALE)])), Some(true));
        assert_eq!(Person::token_vote(&hits(&[("Q1", FEMALE)])), Some(false));
        // A dominant majority (at least twice as many) decides.
        assert_eq!(
            Person::token_vote(&hits(&[("Q1", MALE), ("Q2", MALE), ("Q3", FEMALE)])),
            Some(true)
        );
        assert_eq!(
            Person::token_vote(&hits(&[("Q1", MALE), ("Q2", FEMALE), ("Q3", FEMALE)])),
            Some(false)
        );
        // Evenly split or genuinely unisex: no vote.
        assert_eq!(
            Person::token_vote(&hits(&[("Q1", MALE), ("Q2", FEMALE)])),
            None
        );
        assert_eq!(
            Person::token_vote(&hits(&[("Q1", UNISEX), ("Q2", MALE)])),
            None
        );
        // Non-given names do not vote.
        assert_eq!(Person::token_vote(&hits(&[("Q1", FAMILY)])), None);
        assert_eq!(Person::token_vote(&[]), None);
    }

    #[test]
    fn test_choose_given_name() {
        let male = hit("Q1", MALE | GIVEN, true);
        let female = hit("Q2", FEMALE | GIVEN, true);
        let pool = [&female, &male];

        assert_eq!(
            Person::choose_given_name(&pool, Some(Q_MALE_GENDER))
                .unwrap()
                .qid,
            "Q1",
            "resolved gender prefers its matching item"
        );
        assert_eq!(
            Person::choose_given_name(&[&male], None).unwrap().qid,
            "Q1",
            "without a gender, a single unambiguous item is recorded"
        );
        assert!(
            Person::choose_given_name(&pool, None).is_none(),
            "ambiguous items are not recorded without a gender"
        );
        assert_eq!(
            Person::choose_given_name(&[&female], Some(Q_MALE_GENDER))
                .unwrap()
                .qid,
            "Q2",
            "falls back to a single candidate of the other gender"
        );

        let male_low = hit("Q0", MALE | GIVEN, true);
        assert_eq!(
            Person::choose_given_name(&[&male, &male_low], Some(Q_MALE_GENDER))
                .unwrap()
                .qid,
            "Q0",
            "several same-gender items pick the lowest Q-id"
        );
        assert!(Person::choose_given_name(&[], Some(Q_MALE_GENDER)).is_none());
    }

    #[test]
    fn test_family_qids_sorts_and_deduplicates() {
        let hits = [
            hit("Q2", FAMILY, true),
            hit("Q1", FAMILY, true),
            hit("Q2", FAMILY, false),
            hit("Q3", MALE, true),
        ];
        assert_eq!(
            Person::family_qids(&hits),
            vec!["Q1".to_string(), "Q2".to_string()]
        );
    }

    #[test]
    fn test_resolve_family_name_prefers_full_phrase_then_core() {
        let lookup_full = HashMap::from([
            ("von bismarck".to_string(), vec![hit("Q2", FAMILY, true)]),
            ("bismarck".to_string(), vec![hit("Q1", FAMILY, true)]),
        ]);
        let statements_full = Person::resolve(&["Otto"], "von bismarck", "bismarck", &lookup_full);
        assert_eq!(
            property_values(&statements_full, "P734"),
            vec!["Q2".to_string()]
        );

        // The full phrase has no family-name hit, so the bare last word is used.
        let lookup_core = HashMap::from([("bismarck".to_string(), vec![hit("Q1", FAMILY, true)])]);
        let statements_core = Person::resolve(&["Otto"], "von bismarck", "bismarck", &lookup_core);
        assert_eq!(
            property_values(&statements_core, "P734"),
            vec!["Q1".to_string()]
        );

        // Ambiguous family names are not recorded.
        let lookup_ambiguous = HashMap::from([(
            "manske".to_string(),
            vec![hit("Q1", FAMILY, true), hit("Q2", FAMILY, true)],
        )]);
        let statements_ambiguous =
            Person::resolve(&["Heinrich"], "manske", "manske", &lookup_ambiguous);
        assert!(property_values(&statements_ambiguous, "P734").is_empty());
    }

    #[test]
    fn test_resolve_gender_uses_first_confident_given_name() {
        let lookup = HashMap::from([
            ("rainer".to_string(), vec![hit("Q10", MALE | GIVEN, true)]),
            ("maria".to_string(), vec![hit("Q20", FEMALE | GIVEN, true)]),
        ]);
        let statements = Person::resolve(&["Rainer", "Maria"], "rilke", "rilke", &lookup);
        assert_eq!(
            property_values(&statements, "P21"),
            vec![Q_MALE_GENDER.to_string()]
        );
        assert_eq!(
            property_values(&statements, "P735"),
            vec!["Q10".to_string(), "Q20".to_string()]
        );
    }

    #[test]
    fn test_resolve_deduplicates_given_names() {
        let lookup = HashMap::from([("anna".to_string(), vec![hit("Q1", FEMALE | GIVEN, true)])]);
        let statements = Person::resolve(&["Anna", "Anna"], "smith", "smith", &lookup);
        assert_eq!(property_values(&statements, "P735"), vec!["Q1".to_string()]);
        assert_eq!(
            property_values(&statements, "P21"),
            vec![Q_FEMALE_GENDER.to_string()]
        );
    }
}
