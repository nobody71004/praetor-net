# NOTICE

PRAETOR NET/1 ("pnet")
Copyright (C) 2026 Praetor Net contributors

This project is licensed under the GNU Affero General Public License, version 3
or later (AGPL-3.0-or-later; GPL-3.0-or-later before December 2026). See
`LICENSE` for the full text.

## Vendored dependencies

`vendor/praetor-rs` is the Praetor protocol crate:

Copyright (C) 2026 PRAETOR contributors
SPDX-License-Identifier: AGPL-3.0-or-later here (GPL-3.0-or-later upstream at the vendored commit)

`vendor/tiny_http` is the HTTP server [tiny_http](https://github.com/tiny-http/tiny-http) from its maintained copy
[tiny-http-dh](https://github.com/dheijl/tiny-http-dh) 0.12.4, with less in it (see its README):

Copyright (c) 2014-2019 The tiny-http contributors
SPDX-License-Identifier: MIT OR Apache-2.0

## Scope

This repository contains the PRAETOR NET/1 networking stack, the generic
game-protocol schema, and the reference game server integration under
`crates/pnet-server`. It does not contain a game client, launcher, mod, map or
game content.
