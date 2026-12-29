use axum::http::StatusCode;
use serde_json::Value;
use std::sync::{LazyLock, OnceLock};
use std::time::Duration;
use wikimisc::entity_id::{ItemId, PropertyId};
use wikimisc::sparql_client::{SparqlClient, SparqlError};
use wikimisc::sparql_endpoint::SparqlEndpoint;
use wikimisc::sparql_util::values_clause;
use wikimisc::wikibase::{Reference, Snak, Statement};
use wikimisc::wikidata::{CirrusQuery, Wikidata as WikidataClient};

/// What requests to Wikidata and WDQS say they are. Wikimedia asks for
/// contact information.
const USER_AGENT: &str = wikimisc::user_agent!();

/// Retries of a SPARQL query that failed in a way that may go away on its own.
/// One only: a request is waiting.
const SPARQL_RETRIES: u32 = 1;

/// How many search hits [`Wikidata::search_names_by_class`] looks at.
const NAME_SEARCH_LIMIT: usize = 10;

/// How long one request on the name-lookup fallback may take. The database
/// lookup is the normal path; when it fails, [`crate::person::Person`] falls
/// back to the API, and that fallback must still finish within a request's
/// 60-second budget when Wikidata is slow. A token costs one search and then
/// one label check, so the fallback is bounded at about twice this.
const FALLBACK_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Wikidata;

impl Wikidata {
    pub fn infernal_reference_snak() -> Snak {
        Snak::new_item("P887", "Q131287902") // based on heuristic: Wikidata Infernal
    }

    /// A normal statement with `property` = `value`, referenced to the
    /// Infernal heuristic and to `reason` (a P3452 item).
    pub fn inferred_statement(property: &str, value: &str, reason: &str) -> Statement {
        let snak = Snak::new_item(property, value);
        let reference = Reference::new(vec![
            Self::infernal_reference_snak(),
            Snak::new_item("P3452", reason),
        ]);
        Statement::new_normal(snak, vec![], vec![reference])
    }

    /// The Wikidata Query Service, running `QLever` (WDQS v2).
    pub fn sparql_client() -> Result<&'static SparqlClient, StatusCode> {
        static CLIENT: OnceLock<SparqlClient> = OnceLock::new();
        if let Some(client) = CLIENT.get() {
            return Ok(client);
        }
        let client = SparqlClient::new(SparqlEndpoint::wikidata_main(), USER_AGENT)
            .map_err(|e| Self::sparql_failure(&e))?
            .with_retries(SPARQL_RETRIES);
        Ok(CLIENT.get_or_init(|| client))
    }

    /// Runs a SPARQL query and returns the JSON result.
    pub async fn sparql_json(sparql: &str) -> Result<Value, StatusCode> {
        Self::sparql_client()?
            .query_json(sparql)
            .await
            .map_err(|e| Self::sparql_failure(&e))
    }

    /// Logs a SPARQL failure; the caller's request fails with a 500.
    pub fn sparql_failure(error: &SparqlError) -> StatusCode {
        tracing::warn!(%error, "SPARQL query failed");
        StatusCode::INTERNAL_SERVER_ERROR
    }

    /// The Wikidata API client shared by all requests.
    pub fn client() -> &'static WikidataClient {
        static CLIENT: LazyLock<WikidataClient> = LazyLock::new(|| WikidataClient::new(USER_AGENT));
        &CLIENT
    }

    /// The Wikidata API client for the name-lookup fallback: the shared one,
    /// but with [`FALLBACK_TIMEOUT`] so a stuck request cannot use up the
    /// whole request budget.
    fn fallback_client() -> &'static WikidataClient {
        static CLIENT: LazyLock<WikidataClient> = LazyLock::new(|| {
            let mut client = WikidataClient::new(USER_AGENT);
            client.set_timeout(FALLBACK_TIMEOUT);
            client
        });
        &CLIENT
    }

    /// The Query Service client for the name-lookup fallback: like
    /// [`Self::sparql_client`], but with [`FALLBACK_TIMEOUT`] and no retries.
    fn fallback_sparql_client() -> Result<&'static SparqlClient, StatusCode> {
        static CLIENT: OnceLock<SparqlClient> = OnceLock::new();
        if let Some(client) = CLIENT.get() {
            return Ok(client);
        }
        let client = wikimisc::http::client_builder(USER_AGENT)
            .timeout(FALLBACK_TIMEOUT)
            .build()
            .map_err(|e| {
                tracing::warn!(%e, "cannot build the fallback HTTP client");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
        Ok(CLIENT
            .get_or_init(|| SparqlClient::with_client(SparqlEndpoint::wikidata_main(), client)))
    }

    /// Logs a Wikidata API failure; the caller's request fails with a 500.
    fn api_failure(error: &wikimisc::wikidata::WikidataError) -> StatusCode {
        tracing::warn!(%error, "Wikidata API request failed");
        StatusCode::INTERNAL_SERVER_ERROR
    }

    /// Searches Wikidata via the API for items with the label `name`
    /// (compared case-insensitively) that are an instance of (P31) the class
    /// `p31`. Returns *all* matching items.
    ///
    /// Uses the short-timeout clients: this is only the fallback for a failed
    /// database lookup.
    pub async fn search_names_by_class(name: &str, p31: &str) -> Result<Vec<ItemId>, StatusCode> {
        // It goes into the search and the SPARQL query.
        let p31: ItemId = p31.parse().map_err(|_| StatusCode::BAD_REQUEST)?;
        // A quoted phrase, so the name cannot inject search keywords like `insource:`.
        let phrase = name.replace('"', " ");
        let query =
            CirrusQuery::new(&format!("\"{phrase}\"")).has_statement(PropertyId::new(31), p31);
        let results = Self::fallback_client()
            .search_items(&query.to_string(), NAME_SEARCH_LIMIT)
            .await
            .map_err(|e| Self::api_failure(&e))?;
        if results.is_empty() {
            return Ok(results);
        }
        let values = values_clause("?q", results);

        // Labels are compared in `items_with_label`, so the name never becomes
        // part of the query.
        let sparql = format!(
            r#"SELECT DISTINCT ?q ?label {{
          {values}
          ?q wdt:P31 wd:{p31} ; rdfs:label ?label
          }}"#
        );

        let json = Self::fallback_sparql_client()?
            .query_json(&sparql)
            .await
            .map_err(|e| Self::sparql_failure(&e))?;
        Ok(Self::items_with_label(&json, name))
    }

    /// The items `?q` in a SPARQL result whose `?label` is `label`, ignoring
    /// case: the term store is case-sensitive, but a name is a name.
    fn items_with_label(json: &Value, label: &str) -> Vec<ItemId> {
        let label = label.to_lowercase();
        let mut items: Vec<ItemId> = json["results"]["bindings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|binding| {
                binding["label"]["value"]
                    .as_str()
                    .map(str::to_lowercase)
                    .as_deref()
                    == Some(label.as_str())
            })
            .filter_map(|binding| ItemId::from_uri(binding["q"]["value"].as_str()?).ok())
            .collect();
        items.sort();
        items.dedup();
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wikimisc::wikibase::{EntityType, EntityValue};

    #[test]
    fn test_query_service_uses_qlever() {
        let expected = wikimisc::sparql_endpoint::WIKIDATA_MAIN_URL;
        assert_eq!(
            Wikidata::sparql_client().unwrap().endpoint().url(),
            expected
        );
        assert_eq!(
            Wikidata::fallback_sparql_client().unwrap().endpoint().url(),
            expected
        );
    }

    /// Untrusted item IDs are parsed into an `ItemId` before they go into a
    /// SPARQL query or a URL path; only the canonical form gets through.
    #[test]
    fn test_item_id_gate() {
        for id in ["Q1", "Q42", "Q131287902"] {
            assert!(id.parse::<ItemId>().is_ok(), "{id} should be valid");
        }
        for id in [
            "",
            "Q",
            "Q0",
            "Q01",
            "q42",
            "P31",
            "Q42 ",
            "Q4-2",
            "Q42}",
            "Q1/../x",
            "Q1 } ?x ?y ?z {",
        ] {
            assert!(id.parse::<ItemId>().is_err(), "{id} should be invalid");
        }
    }

    #[tokio::test]
    async fn test_search_names_by_class_rejects_invalid_class() {
        for p31 in ["", "P31", "Q1 } ?x ?y ?z {"] {
            assert_eq!(
                Wikidata::search_names_by_class("Manske", p31).await,
                Err(StatusCode::BAD_REQUEST)
            );
        }
    }

    #[test]
    fn test_items_with_label_matches_case_insensitively() {
        let json = serde_json::json!({"results": {"bindings": [
            {"q": {"value": "http://www.wikidata.org/entity/Q1"}, "label": {"value": "Manske"}},
            {"q": {"value": "http://www.wikidata.org/entity/Q1"}, "label": {"value": "Manske"}},
            {"q": {"value": "http://www.wikidata.org/entity/Q2"}, "label": {"value": "manske"}},
            {"q": {"value": "http://www.wikidata.org/entity/Q3"}, "label": {"value": "Manske\" || true"}},
            {"q": {"value": "http://www.wikidata.org/entity/Q4}"}, "label": {"value": "Manske"}},
        ]}});
        // Same name, whatever the case; anything else does not match.
        assert_eq!(
            Wikidata::items_with_label(&json, "Manske"),
            vec![ItemId::new(1), ItemId::new(2)]
        );
        assert_eq!(
            Wikidata::items_with_label(&json, "MANske"),
            vec![ItemId::new(1), ItemId::new(2)]
        );
        assert!(Wikidata::items_with_label(&json, "Nobody").is_empty());
        assert!(Wikidata::items_with_label(&serde_json::json!({}), "Manske").is_empty());
    }

    #[test]
    fn test_inferred_statement() {
        let statement = Wikidata::inferred_statement("P131", "Q42", "Q96623327");
        assert_eq!(statement.main_snak().property(), "P131");
        let reference = &statement.references()[0];
        assert!(
            reference
                .snaks()
                .iter()
                .any(|snak| snak.property() == "P887")
        );
        assert!(
            reference
                .snaks()
                .iter()
                .any(|snak| snak.property() == "P3452")
        );
    }

    #[tokio::test]
    async fn test_wd_infernal_reference() {
        let snak = Wikidata::infernal_reference_snak();
        assert_eq!(
            snak.data_value().as_ref().unwrap().value().to_owned(),
            wikimisc::wikibase::Value::Entity(EntityValue::new(EntityType::Item, "Q131287902"))
        );
        assert_eq!(snak.property(), "P887");
    }
}
