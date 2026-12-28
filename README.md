# DB Manager

A fast, simple desktop app to browse, query and edit databases. Written in
Rust with [Slint](https://slint.dev). Runs on Windows and Linux; it opens SQLite,
SQL Server, Oracle, PostgreSQL, MySQL and MariaDB.

## Install

**Windows** (64-bit):

| File | |
|---|---|
| `.msi` | Installs it for all users, with an entry in the Start menu; needs an administrator. A newer one replaces the older |
| `.zip` | Nothing to install: `db-manager.exe` is the whole program; start it from any folder |

The files are not signed, so Windows may warn when you open them.

**Linux** (64-bit Intel/AMD; Ubuntu 22.04, Debian 12, Fedora 36 or later):

| File | |
|---|---|
| `.AppImage` | Runs without installing: `chmod +x db-manager-*.AppImage`, then start it |
| `.deb` | Debian, Ubuntu: `sudo apt install ./db-manager_*_amd64.deb` |
| `.rpm` | Fedora: `sudo dnf install ./db-manager-*.x86_64.rpm` |
| `.tar.gz` | Others: `tar xf db-manager-*.tar.gz --strip-components=1 -C ~/.local` |

## What it does

- **Browse:** open a file, drop it on the window (not under Wayland) or pass it on the command
  line. Tables open at once, whatever their size. Click a header to sort.
- **Connect** (Ctrl+O): one dialog for files and servers. Favourites and recent
  connections are on the left. On the right you enter a new one, or paste a
  connection string (ADO.NET, ODBC, JDBC, a URL or `user/password@host:1521/service`).
  Every start begins with nothing open. Query tabs come back and wait until you
  connect to their database.
- **SQL Server:** with a SQL Server login or your Windows user. The tree lists all
  databases of the server, or only one if you name it.
- **Passwords** are kept in Windows Credential Manager, on Linux in the keyring of the
  desktop (GNOME Keyring, KWallet), never in a file.
- **Oracle:** 12c or later, without any Oracle client software. Tables, views,
  procedures, functions and packages of all schemas that the login may see.
- **PostgreSQL:** 12 or later. The tree lists all databases of the server, or only
  one if you name it, with tables, views, procedures and functions of all schemas.
- **MySQL and MariaDB:** MySQL 8.0 or later, tested with 8.4; MariaDB tested with 12.3. The
  tree lists all databases of the server, or only one if you name it.
- **Indexes and triggers** are listed below their table in the tree.
  Each opens on a page of its own.
- **SQL on every structure page:** the SQL is at the top. For views, indexes and
  triggers it can be edited and saved (Ctrl+S). The visual editor below it can be
  switched on and off.
- **Filter** (Ctrl+F): type below a column. Plain text finds what contains it;
  `=x`, `<>x`, `>5`, `<=5`, `null` and `not null` also work.
- **Edit:** changes are collected and highlighted. **Save** writes them in one
  transaction, or nothing at all if a row was changed by someone else in the
  meantime. *Preview SQL* shows the statements first.
- **Query:** several statements, one result each. Run the selection or
  everything, stop it, and find it again in the history. While a tab has an open
  transaction, it shows the buttons *Commit* and *Rollback*.
- **Format and minimize SQL,** with your own style under Settings → SQL format.
- **Structure:** create, rename and drop tables, columns and indexes, and change the type,
  NOT NULL, UNIQUE and default of a column. Set the primary key, and add and drop foreign keys and checks. The SQL is always shown before it runs,
  and can be copied as a script to run it yourself.
- **Values:** a dialog shows long texts and BLOBs whole. Pictures (JPEG, PNG, GIF, BMP, WebP, TIFF, ICO)
  and text files in a BLOB have a preview.
- **Export** a table (with its filter) or a result to CSV, JSON or SQL.
- **Import** such a file into the same or another table, also of another type of
  database. A dialog shows which column gets what: columns with the same name are matched
  already, the others can be chosen or get a fixed value. Columns that are NOT NULL and
  have no default must have one of both. All rows are written, or none. With "Skip rows
  that cannot be imported", all others are written, and a list says why each was skipped.

## Keys

| Key | |
|---|---|
| F10, Alt+F | Open the menu, open the File menu (E, V, Q, H for the others) |
| Ctrl+O, Ctrl+Shift+O | Connect, open a SQLite file |
| Ctrl+N | New query |
| Ctrl+W, Ctrl+Shift+T | Close the tab, open it again |
| Ctrl+Tab | Next tab |
| F5 | Run the query, or reload the table |
| Ctrl+Enter | Run the query |
| Ctrl+S | Save the changes, or the query under a name |
| Ctrl+H | History and saved queries |
| Shift+Alt+F, Shift+Alt+M | Format, minimize |
| Ctrl+/ | Comment lines |
| F2, Enter, or just type | Edit the cell |
| Ctrl+0 | Set NULL |
| Ins, Del | New row, delete rows |
| Ctrl+C, Ctrl+Shift+C, Ctrl+V | Copy, copy with headers, paste cells |

## Good to know

- SQLite: foreign keys are enforced for everything the app does. SQLite itself leaves
  them off by default, so a change that other tools allow can fail here.
- Tables without a usable key, and views, are read-only. The tab says why.
- Import: in CSV, an empty field is NULL and `""` is an empty text, as the export writes
  it. Type `''` as the value for an empty text. The first line must name the columns.
  Files with `;` may have a decimal comma, and dates may be `31.12.2024`. The whole file
  is held in memory.
- Import: with "Skip rows that cannot be imported", rows are written in small steps. When
  it is stopped, the rows before stay.
- Import: SQL files may have `INSERT … VALUES` with plain values for one table; other
  statements in them are not run.
- Import: a column that is numbered by the database (IDENTITY and the like) can keep the
  numbers of the file. A switch in the dialog does that; for SQL Server it is
  `IDENTITY_INSERT`, which needs the right to alter the table. The server goes on after them. Only Oracle does not; there, `ALTER TABLE … MODIFY … GENERATED
  BY DEFAULT AS IDENTITY (START WITH LIMIT VALUE)` does it.
- Changing a column, key or check: SQLite itself can do little more than rename a column, so the app makes the table
  anew with all its rows, indexes and triggers, in one transaction. A new number type turns
  the text `007` into 7; what is no number stays text.
- Changing a primary key: a key that foreign keys of other tables point to cannot be changed
  before those are dropped.
- Changing a column: a text that is too long for the new type is an error in most
  databases; MySQL cuts it when its strict mode is off.
  MariaDB writes the current time into a `timestamp` that is NULL when NULL is forbidden.
- Changing a column: what the server would forget is kept, such as the collation, a comment
  in MySQL or the masking in SQL Server. A mask for texts becomes `default()`, which hides
  everything, when the column is no text any more.
- Linux: without a keyring, passwords are not saved, and the app asks for them.
- Linux: "Windows user" for SQL Server signs in with Kerberos and needs a ticket (`kinit`).
  This is not tested yet.
- SQL Server: test servers often have a certificate that the system does not
  know. Turn on "Trust the server's certificate" for those only.
- SQL Server: `GO` separates batches, as in Management Studio. After an error
  the next batches still run.
- Oracle: changes made in a query tab count only after *Commit*, as in every Oracle
  tool. *Save* in a table commits by itself. Changes of the structure cannot be
  taken back.
- Oracle: a line with only `/` ends a block or a procedure, as in SQL*Plus. What
  `DBMS_OUTPUT` prints appears under Messages.
- Oracle: an empty text is NULL; Oracle knows no difference.
- Oracle: `SYS` signs in as SYSDBA; for others write `name as sysdba` as the user.
- Oracle: connections are not encrypted (no TCPS and no wallets). Oracle's own driver for
  Rust, which is used here, is still a beta version.
- Oracle: in a query, times with a time zone are shown in UTC, and XMLTYPE columns need
  `XMLSERIALIZE`. In tables both are shown as they are.
- PostgreSQL: the connection is encrypted when the server offers it, and unencrypted
  when it does not. An encrypted one needs a certificate that the system knows, or "Trust
  the server's certificate". Kerberos and client certificates are not supported.
- PostgreSQL: after an error inside `BEGIN`, the server refuses everything until
  *Rollback*. *Commit* then takes everything back too, and says so.
- PostgreSQL: a table without a key can still be edited, by the address of its rows
  (`ctid`). Partitioned tables need a key for that.
- PostgreSQL: saving an index or a trigger drops it and makes it again, in one
  transaction. For a view the server allows new columns only at the end.
- PostgreSQL: `COPY … FROM STDIN` and `\` commands belong to `psql` and do not work here.
- MySQL: the connection is encrypted when the server offers it. A new server makes its own
  certificate, which the system does not know: turn on "Trust the server's certificate" if
  you know the server.
- MySQL: every change of the structure is permanent at once, also inside `BEGIN`. When a
  changed trigger or index cannot be saved, the version before is made again.
- MySQL: *Save* is one transaction only for tables whose engine has transactions, such as
  InnoDB; the same goes for an import. With MyISAM, changes before the failing one stay, and the message says so.
- MySQL: a table needs a primary key, or a unique index without NULL, to be edited. Shapes
  (`POINT` and the like) are shown, but cannot be edited.
- MySQL: `BEGIN … END` is understood without `DELIMITER`; scripts that have it work too.
  `LOAD DATA LOCAL` is refused, so that no server can ask for files of this computer.
- MariaDB: signs in with `mysql_native_password`, `ed25519` or `parsec`.
  A `json` column is shown as `longtext`, because that is what the server makes of it.
  Sequences are not listed in the tree. Of tables with a history (`WITH SYSTEM VERSIONING`)
  the rows of now are shown; `FOR SYSTEM_TIME` in a query shows the others.
- MySQL: events are not listed in the tree. `SHOW EVENTS` in a query shows them.
- The formatter leaves procedures and SQL with `IF`, `WHILE` or `BEGIN` as
  they are, and says so.
- The formatter leaves double-quoted names as they are, because SQLite may
  read them as text.
- The SQL editor has no support for input methods (Chinese, Japanese, Korean).

Settings are in `%APPDATA%`, history and the log in `%LOCALAPPDATA%`; on Linux in
`~/.config` and `~/.local/share`. The exact folder is shown under Settings. `DB_MANAGER_HOME` puts everything in another
folder, for example for tests.

## Development

```
# <file> is optional: a database to open, for example D:\data\shop.db
cargo run -p db-manager -- <file>
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

On Linux, building needs a C compiler and `libfontconfig1-dev libxkbcommon-dev libssl-dev`
(Debian, Ubuntu). `packaging/linux/package.sh` packs the release build into `dist/`.
On Windows, `packaging/windows/package.ps1` does that (PowerShell 7 and the .NET SDK).
A tag such as `v0.2.0` builds everything on GitHub and publishes it as a release.

The tests for SQL Server need a server and create the database
`db_manager_test` on it. Without this variable they do nothing:

```
DB_MANAGER_TEST_MSSQL='server|user|password'
```

The same for Oracle; the tests make their tables in the schema of the user:

```
DB_MANAGER_TEST_ORACLE='host:1521/service|user|password'
```

For PostgreSQL each test makes a schema that begins with `t_`:

```
DB_MANAGER_TEST_POSTGRES='host:5432|user|password|database'
```

For MySQL each test makes a database that begins with `dbmt_` and drops it, and one makes
users with such names:

```
DB_MANAGER_TEST_MYSQL='host:3306|user|password'
```

The same tests run against MariaDB, when the variable names such a server.

In the last two a further part, `|trust`, accepts any certificate.

With Docker or Podman, a script starts such a server and prints the variable for it. CI does
the same for every server in `.github/workflows/ci.yml`:

```
export "$(crates/drivers/tests/server.sh postgres:18)"
cargo test -p dbm-drivers --test postgres
```

The others are `mysql:8.4`, `mariadb:12.3`, `mcr.microsoft.com/mssql/server:2022-latest` and
`gvenzl/oracle-free:23-slim-faststart`; Podman may want `docker.io/library/` or `docker.io/` before a name.

| Crate | |
|---|---|
| `crates/core` | Values, edits, SQL tools, export, settings. No UI, no database. |
| `crates/drivers` | The `Session` trait and one module for each database. |
| `crates/app` | The window: Slint files in `ui/`, one Rust module per area. |

`crates/app/src/drive.rs` runs scripts of clicks and keys against the real
window and takes pictures (`--features drive`). After a change of
`app-icon.svg`, run `cargo run --manifest-path packaging/icons/Cargo.toml`.

Licence: AGPL-3.0-only.
