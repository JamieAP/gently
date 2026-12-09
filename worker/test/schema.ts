import schemaSql from "../schema.sql?raw";

// Migrations by file name, which orders them as Wrangler applies them.
const migrations = Object.entries(import.meta.glob<string>("../migrations/*.sql", {
  query: "?raw", import: "default", eager: true,
})).sort(([a], [b]) => a.localeCompare(b));

// Split SQL into statements. Statements end with ";" at the end of a line; a
// CREATE TRIGGER statement ends only at its "END;". Comment lines are dropped.
export function sqlStatements(sql: string, name: string): string[] {
  const statements: string[] = [];
  let statement = "";
  for (const line of sql.split("\n")) {
    if (line.trim().startsWith("--")) continue;
    statement += `${line}\n`;
    const text = statement.trim();
    if (text.endsWith(";") && (!/^CREATE TRIGGER/i.test(text) || /\bEND;$/i.test(text))) {
      statements.push(text);
      statement = "";
    }
  }
  if (statement.trim()) throw new Error(`${name} ends inside a statement`);
  return statements;
}

// Apply SQL one statement at a time.
async function applySql(db: D1Database, sql: string, name: string): Promise<void> {
  for (const statement of sqlStatements(sql, name)) await db.prepare(statement).run();
}

export async function applySchema(db: D1Database): Promise<void> {
  await applySql(db, schemaSql, "schema.sql");
}

// Each migration runs once, after schema.sql, as `wrangler d1 migrations apply`
// does for a deployed database.
export async function applyMigrations(db: D1Database): Promise<void> {
  if (migrations.length === 0) throw new Error("no migrations found");
  for (const [name, sql] of migrations) await applySql(db, sql, name);
}

// Re-run one migration by file name, for tests of a corrective migration whose
// effect is invisible when the earlier migrations already produce the right rows.
export async function applyMigration(db: D1Database, fileName: string): Promise<void> {
  const found = migrations.find(([name]) => name.endsWith(`/${fileName}`));
  if (!found) throw new Error(`migration ${fileName} not found`);
  await applySql(db, found[1], fileName);
}
