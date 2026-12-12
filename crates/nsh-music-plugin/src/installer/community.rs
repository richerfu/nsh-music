//! Public plugin discovery. Selecting an entry still goes through the regular
//! staging, manifest inspection and permission confirmation flow.
use super::*;

const PER_PAGE: usize = 30;
const LIMIT: usize = 1000;
const TOPIC: &str = "mygo-music-plugin";

#[derive(Deserialize)]
struct Results {
    total_count: usize,
    items: Vec<Entry>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Entry {
    pub full_name: String,
    pub description: Option<String>,
    pub stargazers_count: usize,
    #[serde(default)]
    topics: Vec<String>,
    #[serde(default)]
    archived: bool,
}

#[derive(Debug)]
pub struct Page {
    pub items: Vec<Entry>,
    pub more: bool,
}

fn decode(results: Results, page: usize) -> Page {
    let more = results.items.len() == PER_PAGE && page * PER_PAGE < results.total_count.min(LIMIT);
    let items = results
        .items
        .into_iter()
        .filter(|r| {
            !r.archived
                && r.topics.iter().any(|t| t == TOPIC)
                && r.full_name.split_once('/').is_some_and(|(owner, repo)| {
                    validate_gh_segment(owner, &r.full_name).is_ok()
                        && validate_gh_segment(repo, &r.full_name).is_ok()
                })
        })
        .collect();
    Page { items, more }
}

fn url(query: &str, page: usize) -> reqwest::Url {
    let mut url = reqwest::Url::parse("https://api.github.com/search/repositories").unwrap();
    url.query_pairs_mut()
        .append_pair(
            "q",
            format!("{} topic:{TOPIC} archived:false is:public", query.trim()).trim(),
        )
        .append_pair("sort", "stars")
        .append_pair("per_page", &PER_PAGE.to_string())
        .append_pair("page", &page.to_string());
    url
}

pub fn search(query: &str, page: usize) -> Result<Page, InstallerError> {
    let page = page.clamp(1, LIMIT.div_ceil(PER_PAGE));
    let url = url(query, page);
    run_future_blocking(async move {
        let timeout = Duration::from_secs(15);
        let client = build_installer_http_client(timeout)?;
        let response = github_send_with_retry(
            &client,
            url.as_str(),
            "application/vnd.github+json",
            timeout,
        )
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| InstallerError::Http(e.without_url().to_string()))?;
        let results = response
            .json::<Results>()
            .await
            .map_err(|e| InstallerError::Http(e.without_url().to_string()))?;
        Ok(decode(results, page))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn community_query_scopes_search_and_validates_install_targets() {
        let u = url("  歌曲 & Rock  ", 2);
        let params = u.query_pairs().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            params["q"],
            "歌曲 & Rock topic:mygo-music-plugin archived:false is:public"
        );
        assert_eq!(params["page"], "2");
        let mut entry = serde_json::json!({"full_name":"user/repo","stargazers_count":1,"description":null,"topics":[TOPIC]});
        let mut raw = vec![entry.clone(); PER_PAGE];
        entry["full_name"] = "../wrong".into();
        raw[1] = entry;
        raw[2]["archived"] = true.into();
        raw[3]["topics"] = serde_json::json!([]);
        let results =
            || serde_json::from_value(serde_json::json!({"total_count":2000,"items":raw})).unwrap();
        let first = decode(results(), 1);
        assert!(first.more);
        assert_eq!(first.items.len(), PER_PAGE - 3);
        assert!(!decode(results(), 34).more);
    }
}
