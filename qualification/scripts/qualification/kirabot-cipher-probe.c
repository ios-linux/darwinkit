#include <sqlite3.h>
#include <stdio.h>
#include <string.h>

static int open_store(const char *path, const char *key_sql, int flags, sqlite3 **db) {
    return sqlite3_open_v2(path, db, flags, NULL) == SQLITE_OK &&
           sqlite3_exec(*db, "PRAGMA cipher='sqlcipher'; PRAGMA legacy=4", NULL, NULL, NULL) == SQLITE_OK &&
           (!key_sql || sqlite3_exec(*db, key_sql, NULL, NULL, NULL) == SQLITE_OK);
}

static int check_engine(sqlite3 *db) {
    sqlite3_stmt *query = NULL;
    int ok = 0;
    if (sqlite3_prepare_v2(db, "SELECT sqlite3mc_version()", -1, &query, NULL) == SQLITE_OK &&
        sqlite3_step(query) == SQLITE_ROW) {
        const unsigned char *version = sqlite3_column_text(query, 0);
        ok = version && version[0];
    }
    sqlite3_finalize(query);
    return ok;
}

static int check_read(const char *path, const char *key_sql, int expect_match) {
    sqlite3 *db = NULL;
    sqlite3_stmt *query = NULL;
    int ok = 0;
    if (open_store(path, key_sql, SQLITE_OPEN_READONLY, &db)) {
        int rc = sqlite3_prepare_v2(db, "SELECT body FROM notes WHERE notes MATCH 'notebook'", -1, &query, NULL);
        if (rc == SQLITE_OK) rc = sqlite3_step(query);
        if (expect_match && rc == SQLITE_ROW) {
            const unsigned char *body = sqlite3_column_text(query, 0);
            ok = body && strcmp((const char *)body, "paper notebook") == 0;
        } else if (!expect_match) {
            ok = rc == SQLITE_NOTADB;
        }
    }
    sqlite3_finalize(query);
    sqlite3_close(db);
    return ok;
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    const char *key = "PRAGMA key='kira local canary'";
    sqlite3 *db = NULL;
    int created = open_store(argv[1], key, SQLITE_OPEN_CREATE | SQLITE_OPEN_READWRITE, &db) &&
                  check_engine(db) && sqlite3_exec(db, "CREATE VIRTUAL TABLE notes USING fts5(body);"
                                   "INSERT INTO notes VALUES('paper notebook')", NULL, NULL, NULL) == SQLITE_OK;
    sqlite3_close(db);
    if (!created || !check_read(argv[1], key, 1) ||
        !check_read(argv[1], "PRAGMA key='wrong canary'", 0) || !check_read(argv[1], NULL, 0)) {
        return 1;
    }
    puts("{\"engine\":\"SQLite3MultipleCiphers\",\"cipher\":\"sqlcipher\",\"legacy\":4,"
         "\"fts5_match\":true,\"correct_key_reads_canary\":true,\"wrong_key_denied\":true,\"no_key_denied\":true}");
    fflush(stdout);
    return 0;
}
