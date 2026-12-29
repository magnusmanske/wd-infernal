use crate::database;
use anyhow::Result;
use regex::Regex;
use std::fmt::Write as _;
use std::sync::LazyLock;
use wikimisc::mysql_async::{Params, from_row, params, prelude::Queryable};

static RE_INITIAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([A-Z])\b\.? *").expect("initial letter regex"));

/// At most this many items are looked at, and returned.
const MAX_RESULTS: usize = 500;

/// Searches for items with a label that matches a human name with initials.
#[derive(Debug, Copy, Clone)]
pub struct InitialSearch;

impl InitialSearch {
    pub async fn run(query: &str) -> Result<Vec<String>> {
        let query = query.trim();
        let candidate_items = Self::get_candidate_items_from_term_store(query).await?;
        Self::filter_humans(&candidate_items).await
    }

    /// The `items` that are humans (P31:Q5).
    async fn filter_humans(items: &[String]) -> Result<Vec<String>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = database::placeholders(items.len());
        // `STRAIGHT_JOIN` fixes the join order: the candidates first, then
        // their links to Q5. Left to choose, the optimiser can start from the
        // Q5 item, whose incoming links cover a large part of the database,
        // and the query gets slower the more candidates there are.
        let sql = format!(
            r#"SELECT DISTINCT `p`.`page_title`
				    FROM `page` `p`
				    STRAIGHT_JOIN `pagelinks` `pl` ON `pl`.`pl_from` = `p`.`page_id`
				    JOIN `linktarget` `lt` ON `lt`.`lt_id` = `pl`.`pl_target_id`
				    WHERE `p`.`page_title` IN ({placeholders})
					AND `p`.`page_namespace` = 0
					AND `lt`.`lt_namespace` = 0
					AND `lt`.`lt_title` = 'Q5'"#
        );
        let mut conn = database::wikidata().await?;
        let mut results = conn
            .exec_iter(sql, items.to_vec())
            .await?
            .map_and_drop(from_row::<String>)
            .await?;
        drop(conn);
        results.sort();
        Ok(results)
    }

    async fn get_candidate_items_from_term_store(query: &str) -> Result<Vec<String>> {
        let sql = format!(
            r#"SELECT DISTINCT concat('Q',`wbit_item_id`) AS `item`
	    	FROM `wbt_item_terms`,`wbt_term_in_lang`,`wbt_text_in_lang`
	     	WHERE `wbit_term_in_lang_id`=`wbtl_id`
	      	AND `wbtl_text_in_lang_id`=`wbxl_id`
	       	AND `wbxl_text_id` IN (SELECT `wbx_id` FROM `wbt_text`
	       		WHERE `wbx_text` LIKE :q1
	         	AND `wbx_text` RLIKE :q2
	        )
	        LIMIT {MAX_RESULTS}"#
        );
        let params = Self::generate_query_parameters(query);
        let mut conn = database::termstore().await?;
        let results = conn
            .exec_iter(sql, params)
            .await?
            .map_and_drop(from_row::<String>)
            .await?;
        drop(conn);
        Ok(results)
    }

    /// The `LIKE` (`q1`) and `RLIKE` (`q2`) patterns for `query`, in which
    /// each initial stands for a name starting with it. The rest of the query
    /// is user input, and matched literally, so it can't widen the search
    /// (e.g. `%`) or make the database run an expensive regular expression.
    fn generate_query_parameters(query: &str) -> Params {
        let mut q1 = String::new(); // 'A%_A%_Saveliev'
        let mut q2 = String::new(); // '^A.*? A.*? Saveliev$'
        let mut rest = 0;
        for caps in RE_INITIAL.captures_iter(query) {
            let (initial, letter) = (caps.get(0).expect("whole match"), &caps[1]);
            let literal = &query[rest..initial.start()];
            write!(q1, "{}{letter}%_", Self::escape_like(literal))
                .expect("writing to a String cannot fail");
            write!(q2, "{}{letter}.*? ", regex::escape(literal))
                .expect("writing to a String cannot fail");
            rest = initial.end();
        }
        let literal = &query[rest..];
        q1.push_str(&Self::escape_like(literal));
        let q2 = format!("^{q2}{}$", regex::escape(literal));
        params! {
            "q1" => q1,
            "q2" => q2,
        }
    }

    /// `text` as a `LIKE` pattern matching only itself.
    fn escape_like(text: &str) -> String {
        text.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_query_parameters() {
        let query = "A.A.Saveliev";
        let expected = params! {
            "q1" => "A%_A%_Saveliev",
            "q2" => "^A.*? A.*? Saveliev$",
        };
        let params = InitialSearch::generate_query_parameters(query);
        assert_eq!(params, expected);
    }

    #[test]
    fn test_generate_query_parameters_escapes_user_input() {
        for (query, q1, q2) in [
            ("%", r"\%", "^%$"),
            (r"J. St_\(x)", r"J%_St\_\\(x)", r"^J.*? St_\\\(x\)$"),
        ] {
            let expected = params! { "q1" => q1, "q2" => q2 };
            assert_eq!(InitialSearch::generate_query_parameters(query), expected);
        }
    }

    #[test]
    fn test_generate_query_parameters_edge_cases() {
        for (query, q1, q2) in [
            // No input: patterns matching only the empty string.
            ("", "", "^$"),
            // No initials: the whole query is matched literally.
            ("Maria", "Maria", "^Maria$"),
            // Lowercase single letters are not initials.
            ("h.m.Manske", "h.m.Manske", r"^h\.m\.Manske$"),
            // Several initials separated by literal text.
            ("A. B. Smith", "A%_B%_Smith", "^A.*? B.*? Smith$"),
        ] {
            let expected = params! { "q1" => q1, "q2" => q2 };
            assert_eq!(
                InitialSearch::generate_query_parameters(query),
                expected,
                "{query}"
            );
        }
    }

    #[test]
    fn test_escape_like() {
        assert_eq!(InitialSearch::escape_like("plain text"), "plain text");
        assert_eq!(
            InitialSearch::escape_like(r"back\slash %underscore_"),
            r"back\\slash \%underscore\_"
        );
        assert_eq!(InitialSearch::escape_like(""), "");
    }

    #[test]
    #[ignore = "needs the databases, see run_live_tests.sh"]
    fn test_initial_search() {
        database::block_on(async {
            let query = "H.M.Manske";
            let results = InitialSearch::run(query).await.unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0], "Q13520818");
            // Only a literal "%", not every label
            assert!(InitialSearch::run("%").await.unwrap().is_empty());
            // Far too many matches, cut off
            let broad = InitialSearch::run("J. Smith").await.unwrap();
            assert!(!broad.is_empty() && broad.len() <= MAX_RESULTS);
        });
    }
}
