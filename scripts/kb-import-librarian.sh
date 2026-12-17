#!/usr/bin/env bash
# Ingestion de the-book-of-secret-knowledge dans librarian.db.
#
# Le README amont n'est PAS du Markdown : les entrees sont du HTML
#   <a href="URL"><b>Nom</b></a> - description<br>
# Un parseur awk sur `- [` ne trouve que 13 lignes (des cases a cocher).
# Ce script utilise donc un parseur HTML (python3) : 903 entrees reelles.
#
# Usage : scripts/kb-import-librarian.sh [chemin-du-clone]
set -euo pipefail

SRC="${1:-/home/omar0/the-book-of-secret-knowledge}"
DATA_DIR="${ZER0_DATA_DIR:-$HOME/.local/share/zer0gh0st}"
DB="$DATA_DIR/librarian.db"
META="$DATA_DIR/librarian_import.json"
README="$SRC/README.md"

[[ -f "$README" ]] || { echo "README introuvable : $README" >&2; exit 1; }
command -v python3 >/dev/null || { echo "python3 requis" >&2; exit 1; }

mkdir -p "$DATA_DIR"
rm -f "$DB"

commit="$(git -C "$SRC" rev-parse HEAD 2>/dev/null || echo unknown)"
now="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

python3 - "$README" "$DB" "$now" <<'PY'
import re, sqlite3, sys

readme, db, now = sys.argv[1], sys.argv[2], sys.argv[3]

ENTRY = re.compile(
    r'<a href="(https?://[^"]+)"><b>(.+?)</b></a>\s*(?:-\s*(.*?))?\s*(?:<br>)?\s*$'
)
TAG = re.compile(r'<[^>]+>')

cat = ''
rows = []
seen = set()
with open(readme, encoding='utf-8') as f:
    for line in f:
        line = line.rstrip('\n')
        if line.startswith('#### '):
            cat = line[5:].split('&nbsp;')[0].strip()
            continue
        if line.startswith('##### '):
            continue
        m = ENTRY.search(line)
        if not m:
            continue
        url = m.group(1).strip()
        title = TAG.sub('', m.group(2)).strip()
        desc = TAG.sub('', m.group(3) or '').strip()
        if not title or url in seen:
            continue
        seen.add(url)
        rows.append((title, url, cat or 'Uncategorized', desc))

conn = sqlite3.connect(db)
conn.executescript(
    """
    PRAGMA journal_mode=WAL;
    CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE entries (
        id INTEGER PRIMARY KEY,
        title TEXT NOT NULL,
        url TEXT NOT NULL,
        category TEXT NOT NULL,
        description TEXT,
        source TEXT NOT NULL DEFAULT 'book',
        imported_at TEXT NOT NULL
    );
    CREATE VIRTUAL TABLE entries_fts USING fts5(
        title, category, description,
        content='entries', content_rowid='id',
        tokenize='porter unicode61'
    );
    CREATE TRIGGER entries_ai AFTER INSERT ON entries BEGIN
      INSERT INTO entries_fts(rowid,title,category,description)
      VALUES(new.id,new.title,new.category,new.description);
    END;
    """
)
conn.executemany(
    "INSERT INTO entries(title,url,category,description,source,imported_at)"
    " VALUES(?,?,?,?,'book',?)",
    [(t, u, c, d, now) for (t, u, c, d) in rows],
)
conn.executemany(
    "INSERT INTO meta(key,value) VALUES(?,?)",
    [
        ("source", "trimstray/the-book-of-secret-knowledge"),
        ("imported_at", now),
        ("entries_count", str(len(rows))),
        ("license", "MIT"),
    ],
)
conn.commit()
conn.execute("INSERT INTO entries_fts(entries_fts) VALUES('optimize')")
conn.commit()
conn.close()
print(len(rows))
PY

count="$(python3 -c "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); print(c.execute('SELECT COUNT(*) FROM entries').fetchone()[0])" "$DB")"

cat > "$META" <<JSON
{
  "source": "trimstray/the-book-of-secret-knowledge",
  "source_commit": "$commit",
  "imported_at": "$now",
  "entries_count": $count,
  "license": "MIT"
}
JSON

echo "librarian.db : $count entrees"
echo "  base : $DB"
echo "  meta : $META"
