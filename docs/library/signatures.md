# Signed payload access

`Repository::commit_signature(&id)` and `Repository::tag_signature(&id)`
return the signature of a commit or an annotated tag and the exact bytes it
signs, so a server can verify with its own key store instead of running
`gpg`, `gpgsm` or `ssh-keygen` (which `verify_commit` / `verify_tag` do, see
[pretty](pretty.md)).

```rust
if let Some(signed) = repo.commit_signature(&id)? {
    match signed.format() {
        rgit::SignatureFormat::OpenPgp => { /* verify with an OpenPGP library */ }
        rgit::SignatureFormat::Ssh => { /* SSHSIG: namespace "git" */ }
        rgit::SignatureFormat::X509 => { /* CMS detached signature */ }
        _ => { /* unknown armor */ }
    }
    let (signature, payload) = signed.into_parts();
}
```

* `None` means the object is not signed. A wrong object type is
  `Error::Corrupt`, a missing object `Error::ObjectNotFound`.
* `SignedPayload::signature()` is the armored text, ending in a newline;
  `payload()` the signed bytes; `format()` a `SignatureFormat`
  (`OpenPgp`, `Ssh`, `X509`, `Unknown`), detected from the first armor line
  as the command line does (`PGP SIGNATURE` and `PGP MESSAGE` are OpenPGP,
  `SIGNED MESSAGE` X.509, `SSH SIGNATURE` SSH).
* Commits: the header that matches the repository's hash is used,
  `gpgsig` in a SHA-1 repository and `gpgsig-sha256` in a SHA-256 one, as
  `git verify-commit` does. A commit with only the other header counts as
  unsigned. The payload is the raw commit without both headers and their
  continuation lines; the message is kept byte for byte. The signature is
  the header value with the leading space of each continuation line removed.
* Tags: the signature is the trailing armor block of the message; the
  payload is everything before it (headers and message), unchanged.
* Nothing runs a program, reads the environment or the configuration.
  The types are `Send`; the calls block on object reads, so use
  `spawn_blocking` from async code.
* SSH signatures are made for the namespace `git`; the verifier needs the
  signature, the payload, that namespace and an allowed-signers entry.
