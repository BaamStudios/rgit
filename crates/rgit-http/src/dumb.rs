// SPDX-License-Identifier: MIT
//! File access to a repository behind a dumb HTTP server
//! (`Documentation/gitprotocol-http.adoc`, "Dumb Clients"): plain `GET`s
//! of `info/refs`, `HEAD`, `objects/info/*`, loose objects and packs
//! relative to the repository URL. What to fetch is decided by the walker
//! in `rgit-fetch`.

use std::io::Read;

use crate::options::{FollowRedirects, HttpOptions};
use crate::smart::{Discovery, RawReply, Service, SmartHttp};
use crate::url::Url;
use crate::{Error, Result, messages};

/// A session with a dumb HTTP repository.
pub struct DumbHttp {
    session: SmartHttp<'static>,
    info_refs: Option<Vec<u8>>,
}

/// The answer to [`DumbHttp::get`].
pub enum DumbFile {
    /// `200` (or `206` for a range): the body.
    Found {
        /// The body, read as it arrives.
        body: Box<dyn Read + Send>,
        /// The server sent only the requested range (`206`).
        partial: bool,
    },
    /// `404` or `410`: the file does not exist.
    Missing,
    /// `416`: nothing is left after the requested start.
    RangeNotSatisfiable,
}

impl DumbHttp {
    /// A session whose discovery already read `info_refs`.
    pub fn new(session: SmartHttp<'static>, info_refs: Vec<u8>) -> DumbHttp {
        DumbHttp {
            session,
            info_refs: Some(info_refs),
        }
    }

    /// A session for `url` that has not sent any request yet.
    pub fn connect(url: &str, settings: &rgit_transport::Settings<'_>) -> Result<DumbHttp> {
        let session = crate::transport::session_for(url, settings)?;
        Ok(DumbHttp {
            session,
            info_refs: None,
        })
    }

    /// `info/refs`, read on first use. A smart server's advertisement is
    /// [`Error::NotValid`] here.
    pub fn info_refs(&mut self) -> Result<&[u8]> {
        if self.info_refs.is_none() {
            match self.session.discover_any(Service::UploadPack)? {
                Discovery::Dumb(body) => self.info_refs = Some(body),
                Discovery::Smart(_) => {
                    return Err(Error::NotValid {
                        refs_url: format!("{}info/refs", self.session.display_url()),
                    });
                }
            }
        }
        Ok(self.info_refs.as_deref().unwrap_or_default())
    }

    /// The repository URL (after a redirect of `info/refs`).
    pub fn url(&self) -> &Url {
        self.session.url()
    }

    /// The repository URL as git prints it (no credentials, trailing `/`).
    pub fn display_url(&self) -> String {
        self.session.display_url()
    }

    /// The settings in use.
    pub fn options(&self) -> &HttpOptions {
        self.session.options()
    }

    /// Whether files may be read from places a server points to after
    /// the first request (redirects, alternates): `http.followRedirects`
    /// is `true`.
    pub fn follows_all_redirects(&self) -> bool {
        self.session.options().follow_redirects == FollowRedirects::Always
    }

    /// Whether `scheme` may be used for a URL that does not come from the
    /// user (an alternate): `protocol.<scheme>.allow` is `always`.
    pub fn scheme_allowed(&self, scheme: &str) -> bool {
        self.session.options().redirect_schemes.contains(&scheme)
    }

    /// `GET` `url`, from byte `from` on when given.
    pub fn get(&mut self, url: &Url, from: Option<u64>) -> Result<DumbFile> {
        let RawReply {
            status, mut body, ..
        } = self.session.get_raw(url.clone(), from)?;
        match status {
            200 | 206 => Ok(DumbFile::Found {
                body,
                partial: status == 206,
            }),
            404 | 410 => {
                drain(&mut body);
                Ok(DumbFile::Missing)
            }
            416 => {
                drain(&mut body);
                Ok(DumbFile::RangeNotSatisfiable)
            }
            s => {
                drain(&mut body);
                Err(Error::Access {
                    url: url.without_credentials().to_string(),
                    status: Some(s),
                    reason: messages::returned_error(s),
                    remote: Vec::new(),
                })
            }
        }
    }

    /// A WebDAV request: the status and the whole body.
    pub fn request(
        &mut self,
        method: &'static str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>)> {
        let headers = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut reply = self.session.request(method, url.clone(), headers, body)?;
        let mut out = Vec::new();
        reply
            .body
            .read_to_end(&mut out)
            .map_err(|e| Error::Access {
                url: url.without_credentials().to_string(),
                status: None,
                reason: e.to_string(),
                remote: Vec::new(),
            })?;
        Ok((reply.status, out))
    }

    /// `GET` `url` into memory; `None` if it does not exist.
    pub fn get_bytes(&mut self, url: &Url) -> Result<Option<Vec<u8>>> {
        match self.get(url, None)? {
            DumbFile::Found { mut body, .. } => {
                let mut out = Vec::new();
                body.read_to_end(&mut out).map_err(|e| Error::Access {
                    url: url.without_credentials().to_string(),
                    status: None,
                    reason: e.to_string(),
                    remote: Vec::new(),
                })?;
                Ok(Some(out))
            }
            DumbFile::Missing | DumbFile::RangeNotSatisfiable => Ok(None),
        }
    }
}

fn drain(body: &mut Box<dyn Read + Send>) {
    let _ = std::io::copy(&mut body.take(1 << 20), &mut std::io::sink());
}
