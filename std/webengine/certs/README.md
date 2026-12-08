# Root certificates

`roots.pem` is Mozilla's root store as extracted by curl (`https://curl.se/ca/cacert.pem`, "Certificate data from
Mozilla as of: Thu Dec 3 04:12:02 2026 GMT", SHA-256 `e356a5219f234da64b8589947e3a6f1ed9fc0906358c8d354d804bf3c0ff2f12`).
The certificate data is Mozilla's, under the MPL-2.0.

It ships as `Z:\resource\neoweb\certs\roots.pem` (`../data.txt`); NEOWEBE takes it as its whole root store, and a copy
on `C:\resource\neoweb\certs\` first (browser WB8e). To update: download the file again, check it against
`https://curl.se/ca/cacert.pem.sha256`, and replace this one.
