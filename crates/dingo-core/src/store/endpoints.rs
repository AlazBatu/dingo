//! OpenAI-compatible endpoints are local user preferences, never read from a repository.
use super::*;
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub id: String,
    pub base_url: String,
    pub model: String,
}
impl Endpoint {
    pub fn validate(&self) -> Result<(), StoreError> {
        let invalid = |msg: &str| StoreError::InvalidData(msg.into());
        if self.id.is_empty()
            || self.id.len() > 48
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(invalid(
                "use lowercase letters, digits and underscores for the profile ID",
            ));
        }
        if self.model.is_empty()
            || self.model.len() > 256
            || self.model.chars().any(char::is_whitespace)
        {
            return Err(invalid("invalid model ID"));
        }
        let url = Url::parse(&self.base_url).map_err(|_| invalid("invalid base URL"))?;
        let local = match url.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(a)) => a.is_loopback(),
            Some(url::Host::Ipv6(a)) => a.is_loopback(),
            _ => false,
        };
        if self.base_url.trim() != self.base_url
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !(url.scheme() == "https" || (url.scheme() == "http" && local))
        {
            return Err(invalid(
                "use HTTPS or loopback HTTP without credentials, parameters or fragments",
            ));
        }
        Ok(())
    }
    pub fn route(&self) -> String {
        format!("@{}/{}", self.id, self.model)
    }
    pub fn env_name(&self) -> String {
        format!("DINGO_{}_API_KEY", self.id.to_ascii_uppercase())
    }
    pub fn account(&self) -> String {
        format!(
            "profile:{}:{}",
            self.id,
            self.base_url.trim_end_matches('/')
        )
    }
    pub fn key(&self) -> Option<String> {
        std::env::var(self.env_name())
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| crate::credentials::read_provider_api_key(&self.account()))
    }
}
impl SqliteStore {
    pub fn save_endpoint(&self, endpoint: &Endpoint) -> Result<(), StoreError> {
        endpoint.validate()?;
        let changed=self.lock_conn()?.execute("INSERT INTO endpoints(id,base_url,model) VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET model=excluded.model WHERE base_url=excluded.base_url",params![endpoint.id,endpoint.base_url.trim_end_matches('/'),endpoint.model])?;
        if changed == 0 {
            return Err(StoreError::InvalidData(
                "address changed, use a new profile ID".into(),
            ));
        }
        Ok(())
    }
    pub fn endpoints(&self) -> Result<Vec<Endpoint>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare("SELECT id,base_url,model FROM endpoints ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok(Endpoint {
                id: r.get(0)?,
                base_url: r.get(1)?,
                model: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
    pub fn endpoint_for(&self, route: &str) -> Result<Endpoint, StoreError> {
        self.endpoints()?
            .into_iter()
            .find(|p| p.route() == route)
            .ok_or_else(|| StoreError::InvalidData("unknown provider profile or model".into()))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profiles_are_bound_to_address_and_exact_model() {
        let db = SqliteStore::open_in_memory().unwrap();
        let mut ep = Endpoint {
            id: "studio".into(),
            base_url: "http://127.0.0.1:1234/v1/".into(),
            model: "vendor/code".into(),
        };
        db.save_endpoint(&ep).unwrap();
        assert_eq!(
            db.endpoint_for("@studio/vendor/code").unwrap().base_url,
            "http://127.0.0.1:1234/v1"
        );
        assert!(db.endpoint_for("@studio/pro").is_err());
        for u in [
            "http://example.org",
            "https://a:b@example.org",
            "https://example.org/?token=key",
            "https://elsewhere.test/v1",
        ] {
            ep.base_url = u.into();
            assert!(db.save_endpoint(&ep).is_err());
        }
    }
}
