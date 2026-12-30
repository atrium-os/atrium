# platform

What an installed Atrium's system services need before they start, in one place
(docs/spec/conditor.md §5.8). The rc script `atrium-platform` applies it at every
boot, because `/var/run` starts empty and an update may bring a new service.

| File | What |
| --- | --- |
| `etc/accounts` | the services' accounts: name, uid, what for. The group has the same name and number. |
| `etc/atrium-platform.mtree` | their folders, with owner and mode, for `mtree(8)` |
| `etc/jail-files` | empty files in services' jail roots, for manifests that mount a single file |
| `etc/rc.d/atrium-platform` | makes the accounts and folders, installs the image's signed bundles, sets unbound up for `atrium-net`, keeps `sound(4)` from mixing, loads `nullfs`, puts an empty text screen in front of the console's |

A new service in the image adds its account and folders here, not in a script of its own.
The `scripts/*-service.sh` still set up a development machine by hand.
