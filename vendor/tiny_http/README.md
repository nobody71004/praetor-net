# tiny_http, as LeonidaMP uses it

The master, the game servers and the Windows server answer HTTP with [tiny-http](https://github.com/tiny-http/tiny-http). Its last
release (0.12.0) is from 2022 and has two known holes: CVE-2026-66752 (it took any `Transfer-Encoding` for chunked, and one beside
a `Content-Length`: request smuggling) and CVE-2026-66753 (control characters in headers). Its HTTPS needs rustls 0.20, which can
loop for ever on what a client sends (RUSTSEC-2024-0336).

This folder is the source of the maintained copy [tiny-http-dh](https://github.com/dheijl/tiny-http-dh) 0.12.4, which closes them,
runs the TLS handshake outside the thread that accepts connections, and has a limit for its threads. Read line by line against
0.12.0 before it came in. What is different here:

- The name is `tiny_http` again, and it compiles with Rust 1.88 (the original asks for 1.98.1).
- Only rustls (with ring) is left for HTTPS; the parts for OpenSSL and native-tls are out.
- Certificates and keys are read by rustls itself instead of `rustls-pemfile`, which nobody maintains any more.

`CHANGELOG.md` is the one of the copy. Licence: MIT or Apache 2.0, see the two licence files.
