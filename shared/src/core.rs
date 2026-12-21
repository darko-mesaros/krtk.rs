use std::collections::HashMap;

use aws_sdk_dynamodb::operation::put_item::PutItemError;
use aws_sdk_dynamodb::operation::update_item::UpdateItemError;
use aws_sdk_dynamodb::types::{AttributeValue, ReturnValue};
use aws_sdk_dynamodb::Client;
use aws_sdk_dynamodb::error::SdkError;
use aws_sdk_secretsmanager::Client as SecretsClient;
use cuid2::CuidConstructor;
use lambda_http::tracing;
use serde::{Deserialize, Serialize};
use chrono::Utc;

use crate::url_info::UrlInfo;
use crate::safe_browsing::is_url_safe;
use crate::error::AppError;

const URL_LENGTH: u16 = 7;  // The lenght of the shortened URL for CUID2 to generate

/// Builds the value stored in the `SortKey` attribute, which is the **partition key of
/// the `TimeStampIndex` GSI** — not a sort key, despite the attribute's name.
///
/// The name predates per-user ownership. Before authentication every item carried the
/// literal `"LINKS"`, so the GSI had exactly one partition and `list_urls` could query
/// it for "all links". Ownership reuses that same attribute to partition per user, which
/// turns the existing index into a per-owner index with no new GSI and removes what was
/// a single hot partition.
///
/// Renaming the attribute would mean rewriting every item, and renaming the index would
/// mean building a second one and cutting over — both larger migrations than the feature
/// that motivated them. See design.md §2.2.
///
/// Every producer of this value goes through here so no call site hand-assembles it.
pub fn owner_key(owner_sub: &str) -> String {
    format!("USER#{owner_sub}")
}

#[derive(Deserialize)]
pub struct ShortenUrlRequest {
    url_to_shorten: String,
    /// Optional caller-supplied title. When present it takes precedence over the
    /// `<title>` scraped from the target page, so API clients (e.g. `shuk`, whose
    /// targets are presigned S3 objects with no meaningful HTML title) can label
    /// their links. `#[serde(default)]` keeps the field optional on the wire, so
    /// existing clients that only send `url_to_shorten` are unaffected.
    #[serde(default)]
    title: Option<String>,
}

/// Same cap the scraper applies to `<title>`, so a supplied title can never be
/// longer than a scraped one and the links table renders both the same way.
const MAX_TITLE_CHARS: usize = 256;

/// Normalizes a caller-supplied title: strips control characters (newlines, tabs,
/// NUL...) that would break single-line rendering, trims surrounding whitespace,
/// truncates to `MAX_TITLE_CHARS` *characters* (not bytes, so a multi-byte UTF-8
/// filename is never split mid-codepoint), and maps an empty result to `None` so
/// the scraped title is used instead.
///
/// HTML escaping is deliberately NOT done here: Askama escapes on render, and
/// storing pre-escaped text would double-escape it.
fn sanitize_title(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(MAX_TITLE_CHARS).collect())
    }
}

impl ShortenUrlRequest {
    pub async fn validate(self, shortener_domain: &str, secrets_client: &SecretsClient, secret_arn: &str, http_client: &reqwest::Client) -> Result<Self, AppError> {

        // Synchronous validation
        let validated = self.validate_url_format()
            .and_then(|req| req.validate_not_recursive(shortener_domain))?;

        // Async validation (slower)
        validated.validate_safe_browsing(secrets_client, secret_arn, http_client).await
    }
    fn validate_url_format(self) -> Result<Self, AppError> {
        if !is_valid_url(&self.url_to_shorten) {
            return Err(AppError::Validation("Invalid URL Provided".to_string()));
        }
        Ok(self)
    }
    fn validate_not_recursive(self, shortener_domain: &str) -> Result<Self, AppError> {
        if is_recursive_url(&self.url_to_shorten, shortener_domain) {
            return Err(AppError::Validation(format!("Cannot shorten links, already shortened links of {shortener_domain}")));
        }
        Ok(self)
    }

    async fn validate_safe_browsing(self, secrets_client: &SecretsClient, secret_arn: &str, http_client: &reqwest::Client) -> Result<Self, AppError> {
        match is_url_safe(&self.url_to_shorten, secrets_client, secret_arn, http_client).await {
            Ok(true) => Ok(self),
            Ok(false) => Err(AppError::SafeBrowsing("URL flagged as unsafe by Google Safe Browsing".to_string())),
            Err(_) => Ok(self), // Fail open - do not block if the API is down
        }
    }
}

#[derive(Serialize)]
pub struct ShortenUrlResponse {
    shortened_url: String,
}

// Response for when we need all the urls
#[derive(Debug, Serialize)]
pub struct ListShortUrlResponse {
    short_urls: Vec<ShortUrl>,
    last_evaluated_id: Option<String>,
    last_evaluated_timestamp: Option<String>,
    // TODO: Does this one need to be public? 
    pub has_more: bool,
}

// A struct that will contain info about our Short links.
//
// These field names ARE the public API contract: they appear verbatim in the
// /api/links JSON and are what `templates::Link` deserializes for the HTMX
// partial. Do NOT put #[serde(rename = ...)] on them -- DynamoDB attribute
// naming belongs on ShortUrlRow below. (Renaming these to the DynamoDB
// PascalCase names broke both the JSON contract and the HTMX path with a 500.)
#[derive(Debug, Serialize)]
pub struct ShortUrl {
    pub link_id: String,
    original_link: String,
    clicks: u32,
    title: Option<String>,
    description: Option<String>,
    content_type: Option<String>,
    image: Option<String>,
    timestamp: i64,
}

// Persistence shape: mirrors the DynamoDB attribute names exactly, for
// serde_dynamo. Deliberately a separate type from ShortUrl -- a single type
// cannot carry both namings, because serde renames apply to Serialize and
// Deserialize alike.
#[derive(Debug, Deserialize)]
struct ShortUrlRow {
    #[serde(rename = "LinkId")]
    link_id: String,
    #[serde(rename = "OriginalLink")]
    original_link: String,
    #[serde(rename = "Clicks")]
    clicks: u32,
    #[serde(rename = "Title")]
    title: Option<String>,
    #[serde(rename = "Description")]
    description: Option<String>,
    #[serde(rename = "ContentType")]
    content_type: Option<String>,
    #[serde(rename = "Image")]
    image: Option<String>,
    #[serde(rename = "TimeStamp")]
    timestamp: i64,
    /// Cognito `sub` of the owner.
    ///
    /// `Option` because rows written before authentication existed have no `OwnerId`,
    /// and they must still deserialize rather than being silently discarded — the old
    /// `TryFrom` behaviour of dropping unconvertible items is exactly how an ownership
    /// bug would present as links vanishing from the list. FR-7.6 defines such a link
    /// as publicly resolvable but never listed.
    ///
    /// Deliberately absent from `ShortUrl`: ownership is persistence-only and never
    /// appears on the wire (FR-3.1a), so the JSON response is byte-identical to
    /// pre-auth output.
    #[serde(rename = "OwnerId")]
    #[allow(dead_code)] // Read via the query partition, not per-item; kept for integrity checks.
    owner_id: Option<String>,
}

impl From<ShortUrlRow> for ShortUrl {
    fn from(row: ShortUrlRow) -> Self {
        Self {
            link_id: row.link_id,
            original_link: row.original_link,
            clicks: row.clicks,
            title: row.title,
            description: row.description,
            content_type: row.content_type,
            image: row.image,
            timestamp: row.timestamp,
        }
    }
}
// We are passing the DDB client as well as the table name in the UrlShortener struct.
// As this makes sense, this is the only thing in our app that will use the client.
#[derive(Debug)]
pub struct UrlShortener {
    dynamodb_urls_table: String,
    pub shortener_domain: String,
    dynamodb_client: Client,
}

impl UrlShortener {
    pub fn new(dynamodb_urls_table: &str, shortener_domain: &str, dynamodb_client: Client) -> Self {
        Self {
            dynamodb_urls_table: dynamodb_urls_table.to_string(),
            shortener_domain: shortener_domain.to_string(),
            dynamodb_client,
        }
    }

    /// Creates a short link owned by `owner_sub`.
    ///
    /// The owner is a required parameter rather than an `Option` so that an unowned
    /// write is a compile error, not a runtime branch. It is always derived from a
    /// verified credential by the caller (see `owner_from_request`) and never from
    /// request-supplied data — FR-3.2.
    pub async fn shorten_url(
        &self,
        req: ShortenUrlRequest,
        url_info: &UrlInfo,
        owner_sub: &str,
    ) -> Result<ShortUrl, AppError> {

        // Normalize the URL before:
        let normalized_url = normalize_url(&req.url_to_shorten);

        let short_url = self.generate_short_url();

        let mut url_details = url_info
            .fetch_details(&normalized_url)
            .await
            .unwrap_or_default();

        // A caller-supplied title wins over the scraped one. Sanitized here, at the
        // point of use, rather than in `validate()`: nothing in the types forces
        // `validate()` to run first, so this is the only place it is guaranteed.
        // An empty/whitespace-only title sanitizes to None and keeps the scraped one.
        if let Some(title) = req.title.as_deref().and_then(sanitize_title) {
            url_details.title = Some(title);
        }

        // Using the DDB Client from the Struct
        //self.dynamodb_client
        let mut put_item = self
            .dynamodb_client
            .put_item() // Put single item
            .table_name(&self.dynamodb_urls_table) // Table name is from the Struct
            // GSI partition key -- per-owner, see `owner_key`.
            .item("SortKey".to_string(), AttributeValue::S(owner_key(owner_sub)))
            // Authoritative ownership field. Stored alongside `SortKey` so answering
            // "who owns this" never requires parsing a composite key.
            .item("OwnerId", AttributeValue::S(owner_sub.to_string()))
            .item("LinkId", AttributeValue::S(short_url.clone())) // Putting item "LinkId" as
            // String
            .item(
                "OriginalLink",
                AttributeValue::S(normalized_url.clone()),
            ) // Putting item
            // "OriginalLink"
            // as String
            .item("Clicks", AttributeValue::N("0".to_string())); // Putting item "Clicks" a Number,
                                                                 // specifically 0 as this is a new
                                                                 // item.

        // Check if we have some URL details to post also
        if let Some(ref title) = url_details.title {
            put_item = put_item.item("Title", AttributeValue::S(title.to_string()));
        }
        if let Some(ref description) = url_details.description {
            put_item = put_item.item("Description", AttributeValue::S(description.to_string()));
        }
        if let Some(ref content_type) = url_details.content_type {
            put_item = put_item.item("ContentType", AttributeValue::S(content_type.to_string()));
        }
        if let Some(ref image) = url_details.image {
            put_item = put_item.item("Image", AttributeValue::S(image.to_string()));
        }

        // Add the current timestamp
        // NOTE:for future Darko - you deal with the local time vs UTC
        let current_time = Utc::now().timestamp();
        put_item = put_item.item("TimeStamp", AttributeValue::N(current_time.to_string()));

        // Once we are ready, let's send the call
        put_item
            .condition_expression("attribute_not_exists(LinkId)") // We are making a condition to
            // this put_item to be that the
            // "LinkId" cannot already exist
            .send()
            .await
            .map(|_| ShortUrl {
                // Just mapping the oputput to a new struct ShortenUrlResponse
                link_id: short_url,
                original_link: req.url_to_shorten.clone(),
                clicks: 0,
                title: url_details.title,
                description: url_details.description,
                content_type: url_details.content_type,
                image: url_details.image,
                timestamp: current_time, //TODO: Clean this up
            })
            .map_err(|e| match e {
                SdkError::ServiceError(err) => {
                    match err.err() {
                        PutItemError::ConditionalCheckFailedException(e) => {
                            tracing::error!("Error creating link {:?}", e);
                            AppError::Validation("The Link ID we tried to create, already exists. Please try again.".to_string())
                        },
                        other_error => {
                            tracing::error!("Error creating link {:?}", &other_error);
                            AppError::database(SdkError::ServiceError(err))
                        }
                    }
                },
                other_sdk_error => {
                    tracing::error!("Error creating link {:?}", &other_sdk_error);
                    AppError::database(other_sdk_error)
                }
            })
    }
    // Get the url from DynamoDB AND increment the count
    pub async fn retrieve_url(
        &self,
        short_url: &str,
    ) -> Result<Option<String>, AppError> {
        let result = self
            .dynamodb_client
            .get_item()
            .table_name(&self.dynamodb_urls_table)
            .key("LinkId", AttributeValue::S(short_url.to_string()))
            .send()
            .await
            .map(|record| {
                // Succesfull retrieve from DynamoDB
                record.item.and_then(|attributes| {
                    // If there is (Some)thing in the Item
                    attributes.get("OriginalLink").and_then(
                        |v| // If there is Some with an attr "OriginalLink"
                                v.as_s()  // Try to convert it to String
                                .cloned() // Try to Clone the Result so we own it
                                .ok(),
                    ) // Return an Option from Result if all works
                })
            });
        match result {
            Err(e) => {
                tracing::error!("Error retrieving URL: {:?}", e);
                Err(AppError::database(e))
            }
            Ok(result) => Ok(result),
        }
    }
    // Increment Click Count
    pub async fn increment_click_count(
        &self,
        short_url: &str,
    ) -> Result<(), AppError> {
        let result = self
            .dynamodb_client
            .update_item()
            .table_name(&self.dynamodb_urls_table)
            .key("LinkId", AttributeValue::S(short_url.to_string()))
            .update_expression("SET Clicks = Clicks + :val")
            .expression_attribute_values(":val", AttributeValue::N("1".to_string()))
            .condition_expression("attribute_exists(LinkId)")
            .return_values(ReturnValue::AllNew)
            .send()
            .await;

        match result {
            Err(e) => {
                tracing::error!("Error incrementing clicks: {:?}", e);
                Err(AppError::database(e))
            }
            Ok(_) => Ok(()),
        }
    }

    /// Increment a link's click count by `by` in a single `UpdateItem`.
    ///
    /// Identical to `increment_click_count` in every safety property -- it keeps the
    /// `SET Clicks = Clicks + :val` expression, the `attribute_exists(LinkId)` guard
    /// (so an increment for a since-deleted link is skipped, not created, FR-2.4),
    /// the `ReturnValue::AllNew`, and the opaque `AppError::database` mapping ("Data
    /// store operation failed", names no backend service, FR-10.3). The only
    /// difference is `:val` carries the aggregated per-file hit count instead of 1.
    ///
    /// This is what lets one log object with K hits on a link cost ONE write instead
    /// of K (FR-7). `increment_click_count` is kept as the natural unit-of-one API and
    /// keeps its existing call sites and tests.
    ///
    /// Error handling distinguishes the two failure modes on purpose. A
    /// `ConditionalCheckFailedException` means the `attribute_exists(LinkId)` guard
    /// found no such link: the id was valid-SHAPED (the tightened parser only emits
    /// `^/[a-z0-9]{7}$` paths) but is not in the table, i.e. a since-deleted link. That
    /// is the designed skip-not-fail outcome, not a problem, so it is logged at `debug`
    /// and returns `Ok(())` -- it must NOT surface as a warn, or the process_analytics
    /// invalidUrlAlarm would fire on ordinary deleted-link traffic. Every OTHER SDK
    /// error (throttling, an IAM problem, a network fault) is genuinely unexpected, so
    /// it is logged at `error` and returned as `AppError::database` for the caller to
    /// warn on. Only this batch path calls `increment_click_count_by`, so scoping the
    /// downgrade here cannot silence a warn on any other code path.
    pub async fn increment_click_count_by(
        &self,
        short_url: &str,
        by: u64,
    ) -> Result<(), AppError> {
        let result = self
            .dynamodb_client
            .update_item()
            .table_name(&self.dynamodb_urls_table)
            .key("LinkId", AttributeValue::S(short_url.to_string()))
            .update_expression("SET Clicks = Clicks + :val")
            .expression_attribute_values(":val", AttributeValue::N(by.to_string()))
            .condition_expression("attribute_exists(LinkId)")
            .return_values(ReturnValue::AllNew)
            .send()
            .await;

        match result {
            Ok(_) => Ok(()),
            // Expected: the link is valid-shaped but not in the table (deleted). The
            // increment is a no-op by design; skip quietly so the alarm is not tripped.
            Err(SdkError::ServiceError(err))
                if matches!(
                    err.err(),
                    UpdateItemError::ConditionalCheckFailedException(_)
                ) =>
            {
                tracing::debug!(
                    "Skipping click increment for {}: link not found (since deleted)",
                    short_url
                );
                Ok(())
            }
            // Unexpected data store error: this is a genuine signal, keep it loud.
            Err(e) => {
                tracing::error!("Error incrementing clicks: {:?}", e);
                Err(AppError::database(e))
            }
        }
    }

    /// Atomically claims an S3 log object for processing, returning whether THIS
    /// caller won the claim.
    ///
    /// The idempotency guard for at-least-once S3 delivery (FR-5). It writes a marker
    /// row `LinkId = "PROCESSED#<object-key>"` with a conditional
    /// `attribute_not_exists(LinkId)`, so exactly one invocation can ever create it:
    ///   - `Ok(true)`  -- the marker did not exist; this invocation owns the object
    ///                    and should process it.
    ///   - `Ok(false)` -- the marker already existed (`ConditionalCheckFailedException`);
    ///                    the object was already claimed, so skip it entirely.
    ///   - `Err(_)`    -- any other failure, mapped through the opaque `AppError::database`.
    ///
    /// Claimed BEFORE processing, so a mid-file crash LOSES the un-applied increments
    /// rather than re-running the file and double-counting -- under-counting is
    /// acceptable, double-counting is not (FR-5.2, FR-5.3).
    ///
    /// The marker carries a `TtlExpiresAt` ~30 days out so markers self-expire in step
    /// with the log bucket's 30-day retention (a marker is useless once its object is
    /// gone). This only works because the table's TTL is enabled on `TtlExpiresAt`
    /// (`lib/krtk-rs-stack.ts`); the attribute alone is inert, and omitting the table
    /// TTL is how marker rows once accumulated to outnumber real links 3175-to-18.
    /// It deliberately writes NO `SortKey` attribute, so the row never enters
    /// the `TimeStampIndex` GSI (whose partition key is `SortKey`) and therefore can
    /// never appear in `list_urls`. The `PROCESSED#` prefix also cannot collide with a
    /// real cuid2 link id (7 lowercase alphanumerics, no `#`).
    pub async fn claim_log_object(&self, object_key: &str) -> Result<bool, AppError> {
        // ~30 days out, aligned with the log bucket lifecycle. Unix seconds, matching
        // the apiKeyTable TTL convention elsewhere in the project.
        let ttl = (Utc::now() + chrono::Duration::days(30)).timestamp();

        let result = self
            .dynamodb_client
            .put_item()
            .table_name(&self.dynamodb_urls_table)
            .item("LinkId", AttributeValue::S(format!("PROCESSED#{object_key}")))
            .item("TtlExpiresAt", AttributeValue::N(ttl.to_string()))
            .condition_expression("attribute_not_exists(LinkId)")
            .send()
            .await;

        match result {
            Ok(_) => Ok(true),
            Err(SdkError::ServiceError(err))
                if matches!(err.err(), PutItemError::ConditionalCheckFailedException(_)) =>
            {
                // Already claimed by a prior delivery of the same object. Not an error.
                Ok(false)
            }
            Err(e) => {
                tracing::error!("Error claiming log object: {:?}", e);
                Err(AppError::database(e))
            }
        }
    }
    ///
    /// Scoping is enforced by the query itself: the `TimeStampIndex` partition key is
    /// the owner key, so another user's items are not merely filtered out — they are
    /// in a different partition and are never read. There is no code path that returns
    /// a link the caller does not own, and pagination cost is unaffected by how many
    /// links other users hold (FR-3.3).
    pub async fn list_urls(
        &self,
        owner_sub: &str,
        last_evaluated_id: Option<&str>,
        last_evaluated_timestamp: Option<&str>,
    ) -> Result<ListShortUrlResponse, AppError> {
        let partition = owner_key(owner_sub);

        // Run a scan on 25 items, but make it mutable as we may do something in a bit.
        let mut query = self
            .dynamodb_client
            .query()
            .index_name("TimeStampIndex")
            .key_condition_expression("#pk = :pk")
            .expression_attribute_names("#pk", "SortKey")
            .expression_attribute_values(
                ":pk",
                AttributeValue::S(partition.clone())
            )
            .table_name(&self.dynamodb_urls_table)
            .scan_index_forward(false)
            .limit(5);

        // If we have a last_evaluated_id as Some() modify the scan to include the
        // exclusive_start_key() with a value of the last_evaluated_id
        if let (Some(lei), Some(letime)) = (last_evaluated_id, last_evaluated_timestamp) {
            let mut exclusive_start_key = HashMap::new();
            // Must match the queried partition exactly, or DynamoDB rejects the key.
            exclusive_start_key.insert("SortKey".to_string(), AttributeValue::S(partition.clone()));
            exclusive_start_key.insert("LinkId".to_string(), AttributeValue::S(lei.to_string()));
            exclusive_start_key.insert("TimeStamp".to_string(), AttributeValue::N(letime.to_string()));
            query = query.set_exclusive_start_key(Some(exclusive_start_key));
        }

        // Run the scan
        let result = query
            .send()
            .await
            .map_err(AppError::database)?;

        // An empty vector to store all teh short_urls
        let mut short_urls = vec![];

        // If we get somethign back lets do the try_from() for them into the ShortUrl struct
        if let Some(items) = result.items {
            let rows: Vec<ShortUrlRow> = serde_dynamo::from_items(items)
                .map_err(AppError::Serialization)?;
            short_urls = rows.into_iter().map(ShortUrl::from).collect();
        }

        // Set the last_evaluated_id from the result
        // If the key is Empty that means the last page of results has been processed.
                // Extract pagination tokens
        let (last_evaluated_id, last_evaluated_timestamp) = 
            if let Some(last_key) = result.last_evaluated_key {
                (
                    last_key.get("LinkId")
                        .and_then(|v| v.as_s().ok())
                        .map(|s| s.to_string()),
                    last_key.get("TimeStamp")
                        .and_then(|v| v.as_n().ok())
                        .map(|s| s.to_string())
                )
            } else {
                (None, None)
            };
        let has_more = last_evaluated_id.is_some() && last_evaluated_timestamp.is_some();

        // Return the ListShortUrlResponse Struct with all the urls
        Ok(ListShortUrlResponse {
            short_urls,
            last_evaluated_id,
            last_evaluated_timestamp,
            has_more,
        })
    }
    fn generate_short_url(&self) -> String {
        let idgen = CuidConstructor::new().with_length(URL_LENGTH);
        idgen.create_id()
    }
}
    // Normalize the URL
    fn normalize_url(url: &str) -> String {
        if url.starts_with("http://") || url.starts_with("https://") {
            url.to_string()
        } else {
            // Let's default to https://
            format!("https://{}", url.trim_start_matches("//"))
        }
    }
    // Check if URL is valid
    fn is_valid_url(url: &str) -> bool {
        if let Ok(parsed) = url::Url::parse(&normalize_url(url)) {
            // Check if it has a valid scheme and host
        (parsed.scheme() == "http" || parsed.scheme() == "https")
            && parsed.host_str().is_some_and(|host| host.contains('.'))
        } else {
            false
        }
    }

    // Check if the url is not the short URL itself
    fn is_recursive_url(url: &str, shortener_domain: &str) -> bool {
        if let Ok(parsed) = url::Url::parse(&normalize_url(url)) {
        parsed.host_str()
        .map(|host| host == shortener_domain)
            .unwrap_or(false)
        } else {
        false
        }
    }

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SUB: &str = "cognito-sub-123";

    /// Builds the exact item shape `shorten_url` writes to DynamoDB, so these tests fail
    /// if the writer and the `#[serde(rename)]` attributes on `ShortUrlRow` ever drift
    /// apart.
    fn stored_item(with_optionals: bool) -> HashMap<String, AttributeValue> {
        let mut item = HashMap::new();
        item.insert("SortKey".into(), AttributeValue::S(owner_key(TEST_SUB)));
        item.insert("OwnerId".into(), AttributeValue::S(TEST_SUB.into()));
        item.insert("LinkId".into(), AttributeValue::S("abc1234".into()));
        item.insert("OriginalLink".into(), AttributeValue::S("https://example.com/".into()));
        item.insert("Clicks".into(), AttributeValue::N("42".into()));
        item.insert("TimeStamp".into(), AttributeValue::N("1739035776".into()));
        if with_optionals {
            item.insert("Title".into(), AttributeValue::S("Example Domain".into()));
            item.insert("Description".into(), AttributeValue::S("An example".into()));
            item.insert("ContentType".into(), AttributeValue::S("text/html".into()));
            item.insert("Image".into(), AttributeValue::S("https://example.com/og.png".into()));
        }
        item
    }

    #[test]
    fn owner_key_has_the_expected_prefix() {
        assert_eq!(owner_key("abc-123"), "USER#abc-123");
    }

    /// Two owners must land in different GSI partitions, which is what makes listing
    /// scoped by the query rather than by a filter.
    #[test]
    fn owner_keys_are_distinct_per_owner() {
        assert_ne!(owner_key("owner-a"), owner_key("owner-b"));
    }

    #[test]
    fn deserializes_a_fully_populated_item() {
        let url: ShortUrlRow = serde_dynamo::from_item(stored_item(true))
            .expect("a full item written by shorten_url must deserialize");

        assert_eq!(url.link_id, "abc1234");
        assert_eq!(url.original_link, "https://example.com/");
        assert_eq!(url.clicks, 42);
        assert_eq!(url.timestamp, 1_739_035_776);
        assert_eq!(url.title.as_deref(), Some("Example Domain"));
        assert_eq!(url.description.as_deref(), Some("An example"));
        assert_eq!(url.content_type.as_deref(), Some("text/html"));
        assert_eq!(url.image.as_deref(), Some("https://example.com/og.png"));
    }

    #[test]
    fn deserializes_an_item_with_no_scraped_metadata() {
        // shorten_url omits Title/Description/ContentType/Image entirely when scraping
        // yields nothing, so absent (not null) optional attributes must be accepted.
        let url: ShortUrlRow = serde_dynamo::from_item(stored_item(false))
            .expect("an item without scraped metadata must still deserialize");

        assert_eq!(url.link_id, "abc1234");
        assert_eq!(url.clicks, 42);
        assert!(url.title.is_none());
        assert!(url.description.is_none());
        assert!(url.content_type.is_none());
        assert!(url.image.is_none());
    }

    #[test]
    fn deserializes_owner_id_when_present() {
        let url: ShortUrlRow = serde_dynamo::from_item(stored_item(true))
            .expect("a migrated item must deserialize");
        assert_eq!(url.owner_id.as_deref(), Some(TEST_SUB));
    }

    /// Rows written before authentication existed carry no `OwnerId`. They MUST still
    /// deserialize: FR-7.6 defines such a link as publicly resolvable but never listed,
    /// and the old behaviour of discarding unconvertible items is precisely how an
    /// ownership bug would present as links silently vanishing.
    #[test]
    fn deserializes_a_pre_migration_item_with_no_owner() {
        let mut item = stored_item(true);
        item.remove("OwnerId");
        item.insert("SortKey".into(), AttributeValue::S("LINKS".into())); // legacy value

        let url: ShortUrlRow = serde_dynamo::from_item(item)
            .expect("a pre-migration item must still deserialize");
        assert_eq!(url.link_id, "abc1234");
        assert!(
            url.owner_id.is_none(),
            "an unmigrated row must read back as unowned, not fail"
        );
    }

    #[test]
    fn ignores_unknown_attributes_so_new_columns_do_not_break_reads() {
        // Reads must tolerate attributes the struct does not know about, so a writer
        // deployed ahead of a reader cannot break listing.
        let mut item = stored_item(true);
        item.insert("SomeFutureColumn".into(), AttributeValue::S("whatever".into()));

        let url: ShortUrlRow = serde_dynamo::from_item(item)
            .expect("an unknown attribute must not fail deserialization");
        assert_eq!(url.link_id, "abc1234");
    }

    #[test]
    fn a_missing_required_attribute_is_now_an_error_not_a_silent_drop() {
        // This is the regression guard for the bug this change fixes: list_urls used to
        // discard malformed items, so a mapping error presented as links vanishing from
        // the list rather than as a failure.
        let mut item = stored_item(true);
        item.remove("OriginalLink");

        let result: Result<ShortUrlRow, _> = serde_dynamo::from_item(item);
        assert!(result.is_err(), "a missing required attribute must surface as an error");
    }

    #[test]
    fn a_wrongly_typed_attribute_is_an_error() {
        let mut item = stored_item(true);
        item.insert("Clicks".into(), AttributeValue::S("not-a-number".into()));

        let result: Result<ShortUrlRow, _> = serde_dynamo::from_item(item);
        assert!(result.is_err(), "a string in a numeric attribute must surface as an error");
    }

    /// The /api/links JSON field names are a public contract: the browser client and
    /// `templates::Link` both read them. This pins them so a serde rename added for
    /// DynamoDB can never silently leak into the API response again (doing exactly
    /// that returned PascalCase keys and 500'd the HTMX path).
    #[test]
    fn short_url_serializes_with_the_public_snake_case_contract() {
        let row: ShortUrlRow = serde_dynamo::from_item(stored_item(true)).unwrap();
        let json = serde_json::to_value(ShortUrl::from(row)).unwrap();
        let obj = json.as_object().expect("ShortUrl must serialize to an object");

        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "clicks",
                "content_type",
                "description",
                "image",
                "link_id",
                "original_link",
                "timestamp",
                "title",
            ],
            "the /api/links wire shape changed -- this is a breaking API change"
        );

        assert_eq!(obj["link_id"], "abc1234");
        assert_eq!(obj["clicks"], 42);
        assert_eq!(obj["timestamp"], 1_739_035_776i64);
    }

    /// templates::Link is deserialized from the serialized ShortUrl in get_links, so
    /// the two must stay compatible or the HTMX partial 500s.
    #[test]
    fn serialized_short_url_still_deserializes_into_the_template_link() {
        let row: ShortUrlRow = serde_dynamo::from_item(stored_item(true)).unwrap();
        let json = serde_json::to_value(ShortUrl::from(row)).unwrap();
        let link: Result<crate::templates::Link, _> = serde_json::from_value(json);
        assert!(link.is_ok(), "templates::Link must deserialize the API shape: {link:?}");
    }

    #[test]
    fn normalize_url_defaults_to_https_and_preserves_explicit_schemes() {
        assert_eq!(normalize_url("example.com"), "https://example.com");
        assert_eq!(normalize_url("//example.com"), "https://example.com");
        assert_eq!(normalize_url("http://example.com"), "http://example.com");
        assert_eq!(normalize_url("https://example.com"), "https://example.com");
    }

    #[test]
    fn is_valid_url_requires_a_dotted_host() {
        assert!(is_valid_url("example.com"));
        assert!(is_valid_url("https://sub.example.co.uk/path?q=1"));
        assert!(!is_valid_url("localhost"));
        assert!(!is_valid_url("not a url"));
        assert!(!is_valid_url(""));
    }

    #[test]
    fn is_recursive_url_catches_our_own_domain() {
        assert!(is_recursive_url("https://krtk.rs/abc1234", "krtk.rs"));
        assert!(is_recursive_url("krtk.rs/abc1234", "krtk.rs"));
        assert!(!is_recursive_url("https://example.com/", "krtk.rs"));
        // A domain that merely ends with ours must not be treated as recursive.
        assert!(!is_recursive_url("https://notkrtk.rs/x", "krtk.rs"));
    }

    #[test]
    fn shorten_request_title_is_optional_on_the_wire() {
        // Existing clients send only url_to_shorten; that must keep deserializing.
        let legacy: ShortenUrlRequest =
            serde_json::from_str(r#"{"url_to_shorten":"https://example.com"}"#).unwrap();
        assert!(legacy.title.is_none());

        let titled: ShortenUrlRequest = serde_json::from_str(
            r#"{"url_to_shorten":"https://example.com","title":"shuk: report.pdf"}"#,
        )
        .unwrap();
        assert_eq!(titled.title.as_deref(), Some("shuk: report.pdf"));

        let null_title: ShortenUrlRequest =
            serde_json::from_str(r#"{"url_to_shorten":"https://example.com","title":null}"#)
                .unwrap();
        assert!(null_title.title.is_none());
    }

    #[test]
    fn sanitize_title_trims_and_drops_empty() {
        assert_eq!(sanitize_title("  shuk: a.txt  ").as_deref(), Some("shuk: a.txt"));
        assert_eq!(sanitize_title(""), None);
        assert_eq!(sanitize_title("   \t\n "), None);
    }

    #[test]
    fn sanitize_title_strips_control_characters() {
        assert_eq!(
            sanitize_title("shuk:\n evil\r\u{0}name.txt").as_deref(),
            Some("shuk: evilname.txt")
        );
    }

    #[test]
    fn sanitize_title_caps_length_on_char_boundaries() {
        // 300 multi-byte chars: a byte-based cut would panic or split a codepoint.
        let long = "ж".repeat(300);
        let out = sanitize_title(&long).unwrap();
        assert_eq!(out.chars().count(), MAX_TITLE_CHARS);
        assert!(out.chars().all(|c| c == 'ж'));
    }

    #[test]
    fn sanitize_title_keeps_markup_verbatim_for_askama_to_escape() {
        // Escaping on input would double-escape on render.
        assert_eq!(sanitize_title("<b>x</b>").as_deref(), Some("<b>x</b>"));
    }
}
