use crate::reference::{DataValue, Reference, ValueMatch};
use anyhow::{Result, anyhow};
use bookmeta::{Book, BookSources, Isbn, Source};
use reqwest::Client;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::LazyLock;
use std::time::Duration;
use wikibase_rest_api::StatementRank;
use wikibase_rest_api::prelude::*;
use wikimisc::entity_id::ItemId;

const USER_AGENT: &str = wikimisc::user_agent!(
    name = "WikidataInfernal",
    "https://wd-infernal.toolforge.org/; mailto:magnusmanske@toolforge.org"
);

/// Shared by the ISBN metadata sources.
static HTTP_CLIENT: LazyLock<Client> = LazyLock::new(|| {
    wikimisc::http::client_builder(USER_AGENT)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("Failed to build ISBN HTTP client")
});

/// The catalogues queried for book metadata.
///
/// `bookmeta` can query more, but each enabled source is another outgoing
/// request per lookup. Enable another source here and map its ID to a Wikidata
/// property in [`ISBN2wiki::source_id`].
static BOOK_SOURCES: LazyLock<BookSources> = LazyLock::new(|| {
    BookSources::new(HTTP_CLIENT.clone())
        .with_timeout(Duration::from_secs(30))
        .without_all([
            Source::Dnb,
            Source::K10plus,
            Source::Loc,
            Source::Bnf,
            Source::Bne,
            Source::Kb,
            Source::Ndl,
            Source::Crossref,
        ])
});

#[derive(Debug)]
pub struct ISBN2wiki {
    isbn: Isbn,
    values: BTreeMap<String, BTreeMap<DataValue, HashSet<Reference>>>,
    /// The item's current statements, when created from an item; patches are
    /// generated against these, so existing values get references, not duplicates.
    existing: Statements,
    /// Wikidata items that sources say already represent this edition.
    existing_items: BTreeSet<String>,
}

impl ISBN2wiki {
    pub fn new(isbn: &str) -> Option<Self> {
        let mut ret = Self::with_isbn(Isbn::parse(isbn).ok()?);
        ret.add_isbn_values_as_statements();
        Some(ret)
    }

    pub async fn new_from_item(item_id: &str) -> Result<Option<Self>> {
        let item: ItemId = item_id
            .parse()
            .map_err(|_| anyhow!("invalid item ID: {item_id}"))?;
        let entity_id = EntityId::item(item.to_string());
        let api = RestApi::wikidata().map_err(|e| anyhow!("cannot create REST API client: {e}"))?;
        let statements = Statements::get(&entity_id, &api)
            .await
            .map_err(|e| anyhow!("cannot load statements for {item_id}: {e}"))?;
        let Some(isbn) = Self::extract_isbn(&statements) else {
            return Ok(None);
        };

        let mut ret = Self {
            existing: statements,
            ..Self::with_isbn(isbn)
        };
        ret.add_isbn_values_as_statements();

        Ok(Some(ret))
    }

    fn with_isbn(isbn: Isbn) -> Self {
        Self {
            isbn,
            values: BTreeMap::new(),
            existing: Statements::default(),
            existing_items: BTreeSet::new(),
        }
    }

    fn extract_isbn(statements: &Statements) -> Option<Isbn> {
        ["P212", "P957"].into_iter().find_map(|property| {
            let (_, values) = statements
                .statements()
                .iter()
                .find(|(prop, _)| *prop == property)?;
            match values.first()?.value() {
                StatementValue::Value(StatementValueContent::String(value)) => {
                    Isbn::parse(value).ok()
                }
                _ => None,
            }
        })
    }

    /// Queries all sources. Succeeds if at least one of them returned data, so
    /// that one source lacking the book (or being down) does not discard the
    /// others' data.
    pub async fn retrieve(&mut self) -> Result<()> {
        let lookup = BOOK_SOURCES.lookup(&self.isbn).await;
        for failure in &lookup.failures {
            tracing::info!(
                "{} lookup failed: {}",
                failure.source.label(),
                failure.message
            );
        }
        for book in &lookup.books {
            self.add_book(book);
        }
        for item in &lookup.wikidata {
            self.add_existing_item(&item.id);
        }
        if lookup.books.is_empty() && lookup.wikidata.is_empty() {
            return Err(anyhow!("No source returned metadata"));
        }
        Ok(())
    }

    /// The source's own identifier for the edition, and the Wikidata property
    /// it belongs in. It references the source's other statements.
    fn source_id(book: &Book) -> Option<(&'static str, &str)> {
        match book.source {
            Source::GoogleBooks => book.ids.google_books.as_deref().map(|id| ("P675", id)),
            Source::OpenLibrary => book.ids.open_library.as_deref().map(|id| ("P648", id)),
            Source::Goodreads => book.ids.goodreads.as_deref().map(|id| ("P2969", id)),
            _ => None,
        }
    }

    fn add_book(&mut self, book: &Book) {
        let Some((id_property, id)) = Self::source_id(book) else {
            return;
        };
        self.add_reference(
            id_property,
            DataValue::String(id.to_string()),
            Reference::none(),
        );
        let reference = Reference::prop(id_property, id);

        self.add_reference(
            "P31",
            DataValue::Entity("Q571".to_string()),
            reference.clone(),
        );

        if let Some(language) = &book.language {
            let monolingual = |text: &str| DataValue::Monolingual {
                label: text.to_string(),
                language: language.clone(),
            };
            if !book.title.trim().is_empty() {
                self.add_reference("P1476", monolingual(&book.title), reference.clone());
            }
            if let Some(subtitle) = book
                .subtitle
                .as_deref()
                .map(str::trim)
                .filter(|subtitle| !subtitle.is_empty())
            {
                self.add_reference("P1680", monolingual(subtitle), reference.clone());
            }
        }

        for author in &book.authors {
            self.add_reference(
                "P2093",
                DataValue::String(author.clone()),
                reference.clone(),
            );
        }

        if let Some(pages) = book.pages {
            self.add_reference(
                "P1104",
                DataValue::Quantity(i64::from(pages)),
                reference.clone(),
            );
        }

        if let Some(year) = DataValue::year(&book.year) {
            self.add_reference("P577", year, reference);
        }
    }

    fn add_existing_item(&mut self, item_id: &str) {
        if item_id.parse::<ItemId>().is_ok() {
            self.existing_items.insert(item_id.to_string());
        }
    }

    /// The Wikidata items that sources say already represent this edition.
    pub fn existing_items(&self) -> Vec<String> {
        self.existing_items.iter().cloned().collect()
    }

    /// Records a value for `property` with `reference` (deduplicated).
    fn add_reference(&mut self, property: &str, value: DataValue, reference: Reference) {
        self.values
            .entry(property.to_string())
            .or_default()
            .entry(value)
            .or_default()
            .insert(reference);
    }

    fn add_isbn_values_as_statements(&mut self) {
        self.add_reference(
            "P212",
            DataValue::String(self.isbn.isbn13_hyphenated()),
            Reference::none(), // No reference for ISBN
        );
        if let Some(isbn10) = self.isbn.isbn10_hyphenated() {
            self.add_reference(
                "P957",
                DataValue::String(isbn10),
                Reference::none(), // No reference for ISBN
            );
        }
    }

    /// Every collected `(property, value, references)` row, in property and
    /// value order.
    fn value_rows(&self) -> impl Iterator<Item = (&str, &DataValue, &HashSet<Reference>)> {
        self.values.iter().flat_map(|(property, dv2refs)| {
            dv2refs
                .iter()
                .map(move |(datavalue, references)| (property.as_str(), datavalue, references))
        })
    }

    /// A statement for `property` with `datavalue` and `references`.
    fn new_statement(
        property: &str,
        datavalue: &DataValue,
        references: &HashSet<Reference>,
    ) -> Statement {
        let mut statement = Statement::default();
        statement.set_property(PropertyType::property(property.to_owned()));
        statement.set_value(datavalue.as_statement_value());
        Self::add_new_references_to_statement(&mut statement, references);
        statement
    }

    /// Builds a new Wikidata item from the collected values.
    pub fn generate_item(&self) -> Result<Item> {
        let mut ret = Item::default();

        for (property, datavalue, references) in self.value_rows() {
            let statement = Self::new_statement(property, datavalue, references);
            ret.statements_mut()
                .statements_mut()
                .entry(property.to_owned())
                .or_default()
                .push(statement);
        }

        // TODO labels etc
        Ok(ret)
    }

    /// Builds the patch for `item_id`, adding references to existing
    /// statements and new statements for missing values.
    pub fn generate_patch(&self, item_id: &str) -> Result<impl Patch> {
        EntityId::new(item_id)?; // Validates the ID
        let mut statements_new = self.existing.clone();

        for (property, datavalue, references) in self.value_rows() {
            let mut statements: Vec<&mut Statement> = vec![];
            let mut stated_more_precisely = false;
            if let Some(existing) = statements_new.statements_mut().get_mut(property) {
                for statement in existing.iter_mut() {
                    match datavalue.compare(statement.value()) {
                        ValueMatch::Same => statements.push(statement),
                        ValueMatch::MorePrecise => stated_more_precisely = true,
                        ValueMatch::Different => {}
                    }
                }
            }

            // If more than one statement, remove deprecated, and keep only
            // preferred if there is at least one
            if statements.len() > 1 {
                statements.retain(|s| *s.rank() != StatementRank::Deprecated);
                if statements
                    .iter()
                    .any(|s| *s.rank() == StatementRank::Preferred)
                {
                    statements.retain(|s| *s.rank() == StatementRank::Preferred);
                }
            }

            if statements.len() > 1 {
                // More than one possible statement, not sure which, skip
                continue;
            }

            // Only one or no statements, add references to existing,
            // or create new statement with references
            match statements.first_mut() {
                Some(statement) => Self::add_new_references_to_statement(statement, references),
                // A less precise duplicate would only add noise
                None if stated_more_precisely => {}
                None => {
                    let statement = Self::new_statement(property, datavalue, references);
                    drop(statements);
                    statements_new
                        .statements_mut()
                        .entry(property.to_owned())
                        .or_default()
                        .push(statement);
                }
            }
        }

        let patch = statements_new.patch(&self.existing)?;
        Ok(patch)
    }

    fn add_new_references_to_statement(statement: &mut Statement, references: &HashSet<Reference>) {
        let mut sorted: Vec<&Reference> = references.iter().collect();
        sorted.sort();
        for reference in sorted {
            if statement
                .references()
                .iter()
                .any(|ref_group| reference.is_equivalent(ref_group))
            {
                continue;
            }
            if let Some(ref_group) = reference.as_ref_group() {
                statement.references_mut().push(ref_group);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wikibase_rest_api::prelude::TimePrecision;

    fn book(source: Source) -> Book {
        let mut book = Book::new(source);
        book.title = "A title".to_string();
        book.subtitle = Some("A subtitle".to_string());
        book.authors = vec!["An author".to_string()];
        book.year = "1988".to_string();
        book.language = Some("en".to_string());
        book.pages = Some(96);
        book
    }

    fn values(isbn2wiki: &ISBN2wiki) -> BTreeMap<String, Vec<DataValue>> {
        isbn2wiki
            .values
            .iter()
            .map(|(property, values)| (property.clone(), values.keys().cloned().collect()))
            .collect()
    }

    fn statement_json(id: &str, property: &str, content: serde_json::Value) -> serde_json::Value {
        statement_json_rank(id, property, content, "normal")
    }

    fn statement_json_rank(
        id: &str,
        property: &str,
        content: serde_json::Value,
        rank: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": format!("Q1${id}"),
            "property": {"id": property},
            "value": {"type": "value", "content": content},
            "rank": rank,
            "qualifiers": [],
            "references": []
        })
    }

    fn patch_ops(patch: &impl Patch) -> Vec<String> {
        let mut ops: Vec<String> = patch
            .patch()
            .iter()
            .map(|op| {
                let op = serde_json::to_value(op).unwrap();
                format!(
                    "{} {}",
                    op["op"].as_str().unwrap(),
                    op["path"].as_str().unwrap()
                )
            })
            .collect();
        ops.sort();
        ops
    }

    #[tokio::test]
    async fn test_new_from_item_rejects_bad_item() {
        for item in ["Q1/../../x", "P957", ""] {
            assert!(ISBN2wiki::new_from_item(item).await.is_err(), "{item}");
        }
    }

    #[test]
    fn test_new_valid_isbn13() {
        let isbn2wiki = ISBN2wiki::new("9782267027006").expect("valid ISBN-13");
        assert_eq!(isbn2wiki.isbn.isbn13_digits(), "9782267027006");
        assert_eq!(isbn2wiki.isbn.isbn13_hyphenated(), "978-2-267-02700-6");
    }

    #[test]
    fn test_new_valid_isbn10_normalises_to_both_forms() {
        let isbn2wiki = ISBN2wiki::new("2267027003").expect("valid ISBN-10");
        assert_eq!(isbn2wiki.isbn.isbn13_digits(), "9782267027006");
        assert_eq!(
            isbn2wiki.isbn.isbn10_digits().as_deref(),
            Some("2267027003")
        );
    }

    #[test]
    fn test_new_hyphenated_isbn13() {
        let isbn2wiki = ISBN2wiki::new("978-2-267-02700-6").expect("hyphenated ISBN-13");
        assert_eq!(isbn2wiki.isbn.isbn13_digits(), "9782267027006");
    }

    #[test]
    fn test_new_invalid_returns_none() {
        // Bad check digit. (A checksum-valid but unregistered ISBN, such as
        // all zeros, is accepted with its digits as the display form.)
        assert!(
            ISBN2wiki::new("9780140328722").is_none(),
            "invalid ISBN must return None"
        );
    }

    #[test]
    fn test_new_empty_returns_none() {
        assert!(
            ISBN2wiki::new("").is_none(),
            "empty string must return None"
        );
    }

    #[test]
    fn test_new_populates_isbn_statements() {
        let isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let values = values(&isbn2wiki);
        let isbn = Isbn::parse("9782267027006").unwrap();
        assert_eq!(
            values["P212"],
            [DataValue::String(isbn.isbn13_hyphenated())]
        );
        assert_eq!(
            values["P957"],
            [DataValue::String(isbn.isbn10_hyphenated().unwrap())]
        );
    }

    #[test]
    fn test_extract_isbn_reads_p212() {
        let statements = Statements::from_json(&serde_json::json!({
            "P212": [statement_json("1", "P212", "978-2-267-02700-6".into())],
        }))
        .unwrap();
        let isbn = ISBN2wiki::extract_isbn(&statements).unwrap();
        assert_eq!(isbn.isbn13_digits(), "9782267027006");
    }

    #[test]
    fn test_extract_isbn_falls_back_to_p957() {
        let statements = Statements::from_json(&serde_json::json!({
            "P957": [statement_json("1", "P957", "2-267-02700-3".into())],
        }))
        .unwrap();
        let isbn = ISBN2wiki::extract_isbn(&statements).unwrap();
        assert_eq!(isbn.isbn13_digits(), "9782267027006");
    }

    #[test]
    fn test_extract_isbn_handles_missing_and_invalid_values() {
        let empty = Statements::from_json(&serde_json::json!({})).unwrap();
        assert!(ISBN2wiki::extract_isbn(&empty).is_none());

        let non_string = Statements::from_json(&serde_json::json!({
            "P212": [statement_json(
                "1",
                "P212",
                serde_json::json!({"amount": "+1", "unit": "1"}),
            )],
        }))
        .unwrap();
        assert!(ISBN2wiki::extract_isbn(&non_string).is_none());

        // An invalid P212 value falls through to P957.
        let invalid_p212 = Statements::from_json(&serde_json::json!({
            "P212": [statement_json("1", "P212", "not-an-isbn".into())],
            "P957": [statement_json("2", "P957", "2-267-02700-3".into())],
        }))
        .unwrap();
        let isbn = ISBN2wiki::extract_isbn(&invalid_p212).expect("falls back to P957");
        assert_eq!(isbn.isbn13_digits(), "9782267027006");
    }

    #[test]
    fn test_source_id_maps_enabled_sources() {
        let mut google = book(Source::GoogleBooks);
        google.ids.google_books = Some("abc".to_string());
        assert_eq!(ISBN2wiki::source_id(&google), Some(("P675", "abc")));

        let mut open_library = book(Source::OpenLibrary);
        open_library.ids.open_library = Some("OL1M".to_string());
        assert_eq!(ISBN2wiki::source_id(&open_library), Some(("P648", "OL1M")));

        let mut goodreads = book(Source::Goodreads);
        goodreads.ids.goodreads = Some("123".to_string());
        assert_eq!(ISBN2wiki::source_id(&goodreads), Some(("P2969", "123")));

        assert_eq!(ISBN2wiki::source_id(&book(Source::Dnb)), None);
    }

    #[test]
    fn test_add_book_maps_metadata() {
        let mut isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let mut google = book(Source::GoogleBooks);
        google.ids.google_books = Some("abc".to_string());
        isbn2wiki.add_book(&google);

        let values = values(&isbn2wiki);
        assert_eq!(values["P675"], [DataValue::String("abc".to_string())]);
        assert_eq!(values["P31"], [DataValue::Entity("Q571".to_string())]);
        assert_eq!(
            values["P1476"],
            [DataValue::Monolingual {
                label: "A title".to_string(),
                language: "en".to_string(),
            }]
        );
        assert_eq!(
            values["P1680"],
            [DataValue::Monolingual {
                label: "A subtitle".to_string(),
                language: "en".to_string(),
            }]
        );
        assert_eq!(
            values["P2093"],
            [DataValue::String("An author".to_string())]
        );
        assert_eq!(values["P1104"], [DataValue::Quantity(96)]);
        assert_eq!(
            values["P577"],
            [DataValue::Date {
                time: "+1988-00-00T00:00:00Z".to_string(),
                precision: TimePrecision::Year,
            }]
        );
    }

    #[test]
    fn test_add_book_references_metadata_by_source_id() {
        let mut isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let mut google = book(Source::GoogleBooks);
        google.ids.google_books = Some("abc".to_string());
        isbn2wiki.add_book(&google);

        let values = &isbn2wiki.values;
        let title = DataValue::Monolingual {
            label: "A title".to_string(),
            language: "en".to_string(),
        };
        assert_eq!(
            values["P1476"][&title],
            HashSet::from([Reference::prop("P675", "abc")])
        );
    }

    #[test]
    fn test_add_book_ignores_sources_without_id_mapping() {
        let mut isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let mut dnb = book(Source::Dnb);
        dnb.ids.dnb = Some("123".to_string());
        isbn2wiki.add_book(&dnb);

        let values = values(&isbn2wiki);
        // Only the two ISBN statements from `new`.
        assert_eq!(values.len(), 2);
        assert!(!values.contains_key("P31"));
    }

    #[test]
    fn test_add_book_needs_a_language_for_titles() {
        let mut isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let mut google = book(Source::GoogleBooks);
        google.ids.google_books = Some("abc".to_string());
        google.language = None;
        isbn2wiki.add_book(&google);

        let values = values(&isbn2wiki);
        assert!(!values.contains_key("P1476"));
        assert!(!values.contains_key("P1680"));
        assert!(values.contains_key("P2093"));
    }

    #[test]
    fn test_add_book_skips_blank_metadata_and_keeps_all_authors() {
        let mut isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let mut google = book(Source::GoogleBooks);
        google.ids.google_books = Some("abc".to_string());
        google.title = "   ".to_string();
        google.subtitle = Some("  ".to_string());
        google.authors = vec!["First Author".to_string(), "Second Author".to_string()];
        google.pages = None;
        google.year = String::new();
        isbn2wiki.add_book(&google);

        let values = values(&isbn2wiki);
        assert!(!values.contains_key("P1476"), "blank title is skipped");
        assert!(!values.contains_key("P1680"), "blank subtitle is skipped");
        assert!(
            !values.contains_key("P1104"),
            "missing page count is skipped"
        );
        assert!(!values.contains_key("P577"), "missing year is skipped");
        assert_eq!(
            values["P2093"],
            [
                DataValue::String("First Author".to_string()),
                DataValue::String("Second Author".to_string()),
            ]
        );
        assert_eq!(values["P31"], [DataValue::Entity("Q571".to_string())]);
    }

    #[test]
    fn test_add_existing_item_validates() {
        let mut isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        isbn2wiki.add_existing_item("Q1234");
        isbn2wiki.add_existing_item("not an item");
        assert_eq!(isbn2wiki.existing_items(), ["Q1234"]);
    }

    #[test]
    fn test_add_reference_inserts_entry() {
        let mut isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        isbn2wiki.add_reference(
            "P675",
            DataValue::String("TestID".to_string()),
            Reference::none(),
        );
        let values = &isbn2wiki.values;
        assert!(
            values.contains_key("P675"),
            "P675 entry should be present after add_reference"
        );
    }

    #[test]
    fn test_add_reference_deduplicates_same_reference() {
        let mut isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let dv = DataValue::String("SameID".to_string());
        let r = Reference::prop("P675", "SameID");
        isbn2wiki.add_reference("P675", dv.clone(), r.clone());
        isbn2wiki.add_reference("P675", dv.clone(), r.clone());
        let values = &isbn2wiki.values;
        let refs = values["P675"][&dv].len();
        assert_eq!(
            refs, 1,
            "identical references must be deduplicated (HashSet)"
        );
    }

    #[test]
    fn test_add_reference_accumulates_different_references() {
        let mut isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let dv = DataValue::String("BookID".to_string());
        isbn2wiki.add_reference("P675", dv.clone(), Reference::prop("P675", "BookID"));
        isbn2wiki.add_reference("P675", dv.clone(), Reference::prop("P8383", "GoodreadsID"));
        let values = &isbn2wiki.values;
        let refs = values["P675"][&dv].len();
        assert_eq!(
            refs, 2,
            "two distinct references for the same value must both be stored"
        );
    }

    #[test]
    fn test_generate_item_contains_isbn_property() {
        let isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let item = isbn2wiki
            .generate_item()
            .expect("generate_item should succeed");
        // P212 (ISBN-13) must be among the statements
        let has_p212 = !item.statements().property("P212").is_empty();
        assert!(
            has_p212,
            "generated item should contain a P212 (ISBN-13) statement"
        );
    }

    #[test]
    fn test_generate_item_statement_value_matches() {
        let isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let item = isbn2wiki.generate_item().unwrap();
        // The P212 statement value must be the hyphenated ISBN-13 string
        let stmts = item.statements().property("P212");
        assert!(!stmts.is_empty());
        let value = stmts[0].value();
        // StatementValue::Value(StatementValueContent::String(...))
        assert!(
            matches!(
                value,
                StatementValue::Value(StatementValueContent::String(s)) if s.contains('-')
            ),
            "P212 value should be a hyphenated ISBN-13 string"
        );
    }

    #[test]
    fn test_generate_patch_produces_valid_patch() {
        let isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let patch = isbn2wiki.generate_patch("Q1234");
        assert!(
            patch.is_ok(),
            "generate_patch should succeed for valid item ID"
        );
    }

    #[test]
    fn test_generate_patch_invalid_entity_id() {
        let isbn2wiki = ISBN2wiki::new("9782267027006").unwrap();
        let patch = isbn2wiki.generate_patch("not-a-valid-id");
        assert!(
            patch.is_err(),
            "generate_patch should fail for invalid entity ID"
        );
    }

    #[test]
    fn test_generate_patch_against_existing_statements() {
        let existing = Statements::from_json(&serde_json::json!({
            "P212": [statement_json("0", "P212", "978-84-226-4891-8".into())],
            "P957": [statement_json("1", "P957", "84-226-4891-1".into())],
            "P1104": [statement_json("2", "P1104", serde_json::json!({"amount": "+515", "unit": "1"}))],
            "P577": [statement_json("3", "P577", serde_json::json!({
                "time": "+2014-10-00T00:00:00Z",
                "precision": 10,
                "calendarmodel": GREGORIAN_CALENDAR
            }))],
        }))
        .unwrap();
        let mut isbn2wiki = ISBN2wiki {
            existing,
            ..ISBN2wiki::new("84-226-4891-1").unwrap()
        };
        let source = Reference::prop("P648", "OL1M");
        let year_2014 = DataValue::Date {
            time: "+2014-01-01T00:00:00Z".to_string(),
            precision: TimePrecision::Year,
        };
        isbn2wiki.add_reference("P1104", DataValue::Quantity(515), source.clone());
        isbn2wiki.add_reference("P577", year_2014, source.clone());
        isbn2wiki.add_reference("P648", DataValue::String("OL1M".to_string()), source);

        let patch = isbn2wiki.generate_patch("Q1").unwrap();
        // Existing ISBNs: untouched. Same page count: referenced. Year of an
        // existing month: skipped. New ID: added.
        assert_eq!(
            patch_ops(&patch),
            [
                "add /statements/P1104/0/references/0",
                "add /statements/P648/-",
            ]
        );
    }

    /// An `ISBN2wiki` with existing P675 statements and a new P675 value that
    /// carries a real reference, so the rank filter's choice shows up as an op.
    fn with_existing_p675(statements: &[serde_json::Value]) -> ISBN2wiki {
        let existing = Statements::from_json(&serde_json::json!({ "P675": statements })).unwrap();
        let mut ret = ISBN2wiki {
            existing,
            ..ISBN2wiki::new("9782267027006").unwrap()
        };
        ret.add_reference(
            "P675",
            DataValue::String("abc".to_string()),
            Reference::prop("P648", "OL1M"),
        );
        ret
    }

    fn p675_ops(isbn2wiki: &ISBN2wiki) -> Vec<String> {
        patch_ops(&isbn2wiki.generate_patch("Q1").unwrap())
            .into_iter()
            .filter(|op| op.contains("/statements/P675"))
            .collect()
    }

    #[test]
    fn test_generate_patch_skips_ambiguous_existing_values() {
        let isbn2wiki = with_existing_p675(&[
            statement_json("0", "P675", "abc".into()),
            statement_json("1", "P675", "abc".into()),
        ]);
        assert!(
            p675_ops(&isbn2wiki).is_empty(),
            "two equal statements are too ambiguous to patch"
        );
    }

    #[test]
    fn test_generate_patch_ignores_deprecated_existing_value() {
        let isbn2wiki = with_existing_p675(&[
            statement_json_rank("0", "P675", "abc".into(), "deprecated"),
            statement_json_rank("1", "P675", "abc".into(), "normal"),
        ]);
        assert_eq!(
            p675_ops(&isbn2wiki),
            ["add /statements/P675/1/references/0"]
        );
    }

    #[test]
    fn test_generate_patch_prefers_preferred_existing_value() {
        let isbn2wiki = with_existing_p675(&[
            statement_json_rank("0", "P675", "abc".into(), "normal"),
            statement_json_rank("1", "P675", "abc".into(), "normal"),
            statement_json_rank("2", "P675", "abc".into(), "preferred"),
        ]);
        assert_eq!(
            p675_ops(&isbn2wiki),
            ["add /statements/P675/2/references/0"]
        );
    }
}
