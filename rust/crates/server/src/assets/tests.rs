use std::os::unix::fs::symlink;

use super::*;

const NOW: EpochMillis = 1_798_470_000_000;
const SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\"/>";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    assets: Assets,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        for folder in ["state/secrets", "app/art", "outside"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let db = rusqlite::Connection::open(root.join("state").join(DATABASE_FILE)).unwrap();
        db.execute_batch(contract::STATE_TABLES_SQL).unwrap();
        for path in [
            "app/art/logo.svg",
            "outside/icon.svg",
            "state/secrets/key.svg",
        ] {
            std::fs::write(root.join(path), SVG).unwrap();
        }
        let fixture = Self {
            assets: Assets::new(&root.join("state"), vec![1; 32]),
            root,
            _temp: temp,
        };
        fixture.project(None);
        fixture
    }

    fn at(&self, path: &str) -> String {
        self.root.join(path).to_string_lossy().into_owned()
    }

    fn project(&self, icon: Option<&str>) {
        let db = rusqlite::Connection::open(self.at("state/statev2.sqlite")).unwrap();
        db.execute(
            "INSERT OR REPLACE INTO projection_projects
               (project_id, title, workspace_root, scripts_json, created_at, updated_at, favicon_path)
             VALUES ('p', 'p', ?1, '[]', '', '', ?2)",
            rusqlite::params![self.at("app"), icon],
        )
        .unwrap();
    }

    fn create(&self, cwd: &str) -> UnaryResult {
        let payload = json!({ "resource": { "_tag": "project-favicon", "cwd": cwd } });
        self.assets.create_url_at(&payload, NOW)
    }

    fn error(&self) -> String {
        match self.create(&self.at("app")) {
            Err(Failure::Fail(error)) => error["_tag"].as_str().unwrap().to_owned(),
            other => panic!("expected a typed failure, got {other:?}"),
        }
    }

    fn url(&self) -> String {
        let answer = self.create(&self.at("app")).unwrap();
        answer["relativeUrl"].as_str().unwrap().to_owned()
    }

    fn get_at(&self, url: &str, headers: &[(HeaderName, &str)], now: EpochMillis) -> Response {
        let headers = headers
            .iter()
            .map(|(name, value)| (name.clone(), value.parse().unwrap()))
            .collect();
        let rest = url.strip_prefix("/api/assets/").unwrap();
        self.assets.serve_at(rest, &Method::GET, &headers, now)
    }

    fn status(&self, url: &str) -> u16 {
        self.get_at(url, &[], NOW).status().as_u16()
    }
}

async fn body(response: Response) -> Vec<u8> {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    bytes.unwrap().to_vec()
}

#[tokio::test]
async fn a_signed_icon_is_served_until_it_expires() {
    let fixture = Fixture::new();
    std::fs::write(fixture.at("app/favicon.svg"), SVG).unwrap();
    let answer = fixture.create(&fixture.at("app")).unwrap();
    let expires = answer["expiresAt"].as_i64().unwrap();
    assert!(expires > NOW + TOKEN_BUCKET_MS && expires % TOKEN_BUCKET_MS == 0);
    assert_eq!(answer["sourcePath"], "favicon.svg");

    let url = answer["relativeUrl"].as_str().unwrap();
    let response = fixture.get_at(url, &[], expires - 1);
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()[CONTENT_TYPE], "image/svg+xml");
    assert!(response.headers().contains_key(CONTENT_SECURITY_POLICY));
    assert_eq!(body(response).await, SVG.as_bytes());
    assert_eq!(fixture.get_at(url, &[], expires).status(), 404);
}

#[test]
fn a_token_that_was_not_signed_here_opens_nothing() {
    let fixture = Fixture::new();
    std::fs::write(fixture.at("app/favicon.svg"), SVG).unwrap();
    let url = fixture.url();
    let token = url.split('/').nth(3).unwrap();
    let (payload, signature) = token.split_once('.').unwrap();
    let claims = json!({
        "version": 1,
        "kind": "project-favicon-external",
        "filePath": fixture.at("outside/icon.svg"),
        "expiresAt": NOW + 1000,
    });
    let forged = encode_base64url(claims.to_string().as_bytes());
    let other = Signer::new(vec![2; 32]).sign(&forged);
    assert_eq!(fixture.status(&format!("/api/assets/{token}/any")), 200);
    for refused in [
        format!("{forged}.{signature}/a.svg"),
        format!("{forged}.{other}/a.svg"),
        format!("{payload}/a.svg"),
        format!("{payload}./a.svg"),
        format!(".{signature}/a.svg"),
        token.to_owned(),
        "/a.svg".into(),
        String::new(),
    ] {
        assert_eq!(fixture.status(&format!("/api/assets/{refused}")), 404);
    }
}

#[test]
fn an_icon_cannot_lead_out_of_the_project_or_to_the_servers_own_files() {
    let fixture = Fixture::new();
    let icon = fixture.at("app/favicon.svg");
    let point_to = |target: &str| {
        let _ = std::fs::remove_file(&icon);
        symlink(target, &icon).unwrap();
    };
    point_to("art/logo.svg");
    let url = fixture.url();
    assert_eq!(fixture.status(&url), 200);

    // Repointing the link after the URL was signed opens nothing new.
    point_to("../outside/icon.svg");
    assert_eq!(fixture.error(), "AssetProjectFaviconNotFoundError");
    assert_eq!(fixture.status(&url), 404);

    // A person may choose a file elsewhere, but not one of the server's.
    fixture.project(Some(&fixture.at("outside/icon.svg")));
    let url = fixture.url();
    assert_eq!(fixture.status(&url), 200);
    std::fs::remove_file(fixture.at("outside/icon.svg")).unwrap();
    symlink(
        fixture.at("app/art/logo.svg"),
        fixture.at("outside/icon.svg"),
    )
    .unwrap();
    assert_eq!(fixture.status(&url), 404);
    fixture.project(Some(&fixture.at("state/secrets/key.svg")));
    assert_eq!(fixture.error(), "AssetProjectFaviconNotFoundError");
}

#[test]
fn only_pictures_are_signed() {
    let fixture = Fixture::new();
    std::fs::write(fixture.at("app/notes.txt"), "x").unwrap();
    fixture.project(Some("notes.txt"));
    assert_eq!(fixture.error(), "AssetPreviewTypeValidationError");
    fixture.project(None);
    symlink("notes.txt", fixture.at("app/favicon.svg")).unwrap();
    assert_eq!(fixture.error(), "AssetPreviewTypeValidationError");
}

#[test]
fn only_a_known_projects_icon_is_signed() {
    let fixture = Fixture::new();
    let answer = fixture.create(&fixture.at("app")).unwrap();
    let url = answer["relativeUrl"].as_str().unwrap();
    assert!(url.ends_with("/project-favicon-missing"));
    assert!(answer.get("sourcePath").is_none());
    assert_eq!(fixture.status(url), 404);

    for elsewhere in ["outside", "app/", "app/art"] {
        let Err(Failure::Fail(error)) = fixture.create(&fixture.at(elsewhere)) else {
            panic!("{elsewhere} is not a project");
        };
        assert_eq!(error["_tag"], "AssetWorkspaceContextNotFoundError");
    }
    std::fs::remove_dir_all(fixture.at("app")).unwrap();
    assert_eq!(fixture.error(), "AssetWorkspaceRootNormalizationError");
}

#[tokio::test]
async fn parts_and_known_copies_are_answered_as_such() {
    let fixture = Fixture::new();
    std::fs::write(fixture.at("app/favicon.svg"), "0123456789").unwrap();
    let url = fixture.url();
    let get = |name: HeaderName, value: &str| fixture.get_at(&url, &[(name, value)], NOW);
    for (range, status, part) in [
        ("bytes=1-3", 206, "123"),
        ("bytes=7-99", 206, "789"),
        ("bytes=-2", 206, "89"),
        ("bytes=-99", 206, "0123456789"),
        ("bytes=10-", 416, ""),
        ("bytes=-0", 416, ""),
        ("bytes=99999999999999999999-", 416, ""),
        ("bytes=3-1", 200, "0123456789"),
        ("bytes=1-2,4-5", 200, "0123456789"),
        ("items=1-2", 200, "0123456789"),
    ] {
        let response = get(RANGE, range);
        assert_eq!(response.status(), status, "{range}");
        assert_eq!(body(response).await, part.as_bytes(), "{range}");
    }
    let etag = get(RANGE, "x").headers()[ETAG].to_str().unwrap().to_owned();
    for known in [
        "*".to_owned(),
        etag.clone(),
        etag[2..].to_owned(),
        format!("\"a\", {etag}"),
    ] {
        assert_eq!(get(IF_NONE_MATCH, &known).status(), 304, "{known}");
    }
    assert_eq!(get(IF_NONE_MATCH, "\"a\"").status(), 200);
}

#[test]
fn dates_are_written_as_http_does() {
    assert_eq!(http_date(1_767_225_600), "Thu, 01 Jan 2026 00:00:00 GMT");
}
