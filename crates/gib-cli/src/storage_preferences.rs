use gib_core::storage::{
    S3Settings, StorageRegistration, StorageRegistrationError, StorageRegistry, StorageSettings,
    ValidatedStorage, WebDavSettings,
};
use toml_edit::{DocumentMut, Item, Table, TableLike, value};

const STORAGE: &str = "storage";
const TYPE: &str = "type";
const ACCESS_KEY: &str = "access_key";
const SECRET_KEY: &str = "secret_key";
const USERNAME: &str = "username";
const PASSWORD: &str = "password";

pub(crate) fn list(
    document: &DocumentMut,
) -> Result<Vec<StorageRegistration>, StorageRegistrationError> {
    let table = storage_table(document)?;
    let Some(table) = table else {
        return Ok(Vec::new());
    };
    let registry = index(Some(table))?;
    registry
        .keys()
        .map(|key| {
            let entry = table.get(key).and_then(Item::as_table_like).ok_or(
                StorageRegistrationError::InvalidConfig("expected a storage entry table"),
            )?;
            StorageRegistration::from_config(key, decode(entry)?)
        })
        .collect()
}

pub(crate) fn add(
    document: &mut DocumentMut,
    name: &str,
    candidate: ValidatedStorage,
    warn_if_replacing: impl FnOnce(&str),
) -> Result<StorageRegistration, StorageRegistrationError> {
    let (registration, previous_key) =
        index(storage_table(document)?)?.add(name, candidate, warn_if_replacing)?;
    Ok(write_entry(document, registration, previous_key))
}

pub(crate) fn save(
    document: &mut DocumentMut,
    previous_name: Option<&str>,
    name: &str,
    candidate: ValidatedStorage,
) -> Result<StorageRegistration, StorageRegistrationError> {
    let (registration, previous_key) =
        index(storage_table(document)?)?.save(previous_name, name, candidate)?;
    Ok(write_entry(document, registration, previous_key))
}

fn write_entry(
    document: &mut DocumentMut,
    registration: StorageRegistration,
    previous_key: Option<String>,
) -> StorageRegistration {
    if document.get(STORAGE).is_none() {
        document[STORAGE] = Item::Table(Table::new());
    }
    let table = document[STORAGE]
        .as_table_like_mut()
        .expect("storage table already checked");
    if let Some(previous_key) = previous_key {
        table.remove(&previous_key);
    }
    table.insert(
        registration.name(),
        Item::Table(encode(registration.settings())),
    );
    registration
}

pub(crate) fn remove(
    document: &mut DocumentMut,
    name: &str,
) -> Result<(), StorageRegistrationError> {
    let key = index(storage_table(document)?)?.remove(name)?;
    let table = document[STORAGE]
        .as_table_like_mut()
        .expect("registration key came from a storage table");
    table.remove(&key);
    if table.is_empty() {
        document.remove(STORAGE);
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn contains_credentials(document: &DocumentMut) -> bool {
    document
        .get(STORAGE)
        .and_then(Item::as_table_like)
        .is_some_and(|table| {
            table.iter().any(|(_, item)| {
                item.as_table_like().is_some_and(|entry| {
                    matches!(
                        entry.get(TYPE).and_then(Item::as_str),
                        Some("s3" | "webdav")
                    ) || [ACCESS_KEY, SECRET_KEY, USERNAME, PASSWORD]
                        .iter()
                        .any(|field| entry.contains_key(field))
                })
            })
        })
}

fn storage_table(
    document: &DocumentMut,
) -> Result<Option<&dyn TableLike>, StorageRegistrationError> {
    document
        .get(STORAGE)
        .map(|item| {
            item.as_table_like()
                .ok_or(StorageRegistrationError::InvalidConfig(
                    "expected a storage table",
                ))
        })
        .transpose()
}

fn index(table: Option<&dyn TableLike>) -> Result<StorageRegistry, StorageRegistrationError> {
    StorageRegistry::new(
        table
            .into_iter()
            .flat_map(|table| table.iter().map(|(key, _)| key)),
    )
}

fn decode(table: &dyn TableLike) -> Result<StorageSettings, StorageRegistrationError> {
    use StorageRegistrationError::{InvalidConfig, InvalidS3Settings};

    let field = |key| table.get(key).and_then(Item::as_str);
    match field(TYPE) {
        Some("local") => Ok(StorageSettings::Local {
            path: field("path")
                .ok_or(InvalidConfig("Local storage needs an absolute path"))?
                .to_owned(),
        }),
        Some("s3") => {
            let required = |key, error| field(key).ok_or(InvalidS3Settings(error));
            let endpoint = table
                .get("endpoint")
                .map(|item| {
                    item.as_str()
                        .ok_or(InvalidS3Settings("S3 endpoint must be a string"))
                })
                .transpose()?;
            S3Settings::new(
                required("region", "S3 storage needs a region")?,
                required("bucket", "S3 storage needs a bucket")?,
                required(ACCESS_KEY, "S3 storage needs an access key")?,
                required(SECRET_KEY, "S3 storage needs a secret key")?,
                endpoint,
            )
            .map(StorageSettings::S3)
        }
        Some("webdav") => {
            let required = |key| {
                field(key).ok_or(InvalidConfig(
                    "WebDAV storage needs a URL, username and password",
                ))
            };
            WebDavSettings::new(required("url")?, required(USERNAME)?, required(PASSWORD)?)
                .map(StorageSettings::WebDav)
        }
        _ => Err(InvalidConfig("storage needs a supported backend type")),
    }
}

fn encode(settings: &StorageSettings) -> Table {
    let mut table = Table::new();
    match settings {
        StorageSettings::Local { path } => {
            table[TYPE] = value("local");
            table["path"] = value(path.as_str());
        }
        StorageSettings::S3(settings) => {
            let (access_key, secret_key) = settings.credentials();
            table[TYPE] = value("s3");
            table["region"] = value(settings.region());
            table["bucket"] = value(settings.bucket());
            table[ACCESS_KEY] = value(access_key);
            table[SECRET_KEY] = value(secret_key);
            if let Some(endpoint) = settings.endpoint() {
                table["endpoint"] = value(endpoint);
            }
        }
        StorageSettings::WebDav(settings) => {
            let (username, password) = settings.credentials();
            table[TYPE] = value("webdav");
            table["url"] = value(settings.url());
            table[USERNAME] = value(username);
            table[PASSWORD] = value(password);
        }
    }
    table
}
