/**
 * Idempotent mock-data seeder for automated UI and API testing.
 *
 * Requires `DATABASE_URL` pointing at a migrated `hoie-database` instance
 * (`doc-server migrate` or a booted `doc-server`).
 *
 * Usage:
 *   DATABASE_URL=database://doc:pass@localhost:5454 bun run seed
 */
import {
  Client,
  Insert,
  KeyRange,
  Query,
  Uuid,
  configFromUrl,
  json,
  now,
} from "@hoie/database-client";
import { markdownToDoc } from "../src/client/common/editor/markdown";

export const hashPassword = (password: string): Promise<string> =>
  Bun.password.hash(password, {
    algorithm: "argon2id",
    memoryCost: 19456,
    timeCost: 2,
  });

export const SEED_IDS = {
  ownerUser: Uuid.parse("00000000-0000-4000-8000-000000000001"),
  memberUser: Uuid.parse("00000000-0000-4000-8000-000000000002"),
  groupEveryone: Uuid.parse("00000000-0000-4000-8000-000000000010"),
  spaceGeneral: Uuid.parse("00000000-0000-4000-8000-000000000020"),
  spaceEngineering: Uuid.parse("00000000-0000-4000-8000-000000000021"),
  spaceMemberOwnerGeneral: Uuid.parse("00000000-0000-4000-8000-000000000030"),
  spaceMemberGroupGeneral: Uuid.parse("00000000-0000-4000-8000-000000000031"),
  spaceMemberOwnerEng: Uuid.parse("00000000-0000-4000-8000-000000000032"),
  pageWelcome: Uuid.parse("00000000-0000-4000-8000-000000000100"),
  pageArchitecture: Uuid.parse("00000000-0000-4000-8000-000000000101"),
  pageChecklist: Uuid.parse("00000000-0000-4000-8000-000000000102"),
  pageRunbook: Uuid.parse("00000000-0000-4000-8000-000000000103"),
};

const ensureUser = async (
  client: Client,
  id: Uuid,
  email: string,
  name: string,
  role: "owner" | "member",
  password: string
): Promise<Uuid> => {
  const existing = await client.queryOpt(
    Query.table("users").index("users_email_key", KeyRange.eq([email.toLowerCase()]))
  );
  if (existing) return existing.get("id") as Uuid;

  await client.insert(
    Insert.into("users")
      .columns([
        "id",
        "email",
        "name",
        "password_hash",
        "role",
        "preferences",
        "created_at",
        "updated_at",
        "email_from_provider",
      ])
      .values([
        id,
        email.toLowerCase(),
        name,
        await hashPassword(password),
        role,
        json({}),
        now(),
        now(),
        false,
      ])
      .onConflictDoNothing()
  );
  return id;
};

export const seedDoc = async (databaseUrl: string): Promise<{ pages: number }> => {
  const client = await Client.connect(configFromUrl(databaseUrl));
  try {
    const adminPassword = process.env.ADMIN_PASSWORD || "docadmin123";
    const ownerId = await ensureUser(client, SEED_IDS.ownerUser, "admin@example.com", "Admin", "owner", adminPassword);
    const memberId = await ensureUser(client, SEED_IDS.memberUser, "alex@example.com", "Alex", "member", "docmember123");

    const groupRow = await client.queryOpt(
      Query.table("groups").index("groups_name_key", KeyRange.eq(["everyone"]))
    );
    const everyoneId = groupRow ? (groupRow.get("id") as Uuid) : SEED_IDS.groupEveryone;
    if (!groupRow) {
      await client.insert(
        Insert.into("groups")
          .columns(["id", "name", "is_default", "created_by", "created_at", "updated_at"])
          .values([everyoneId, "Everyone", true, ownerId, now(), now()])
          .onConflictDoNothing()
      );
    }
    for (const userId of [ownerId, memberId]) {
      await client.insert(
        Insert.into("group_members")
          .columns(["group_id", "user_id", "created_at"])
          .values([everyoneId, userId, now()])
          .onConflictDoNothing()
      );
    }

    const spaces = [
      { id: SEED_IDS.spaceGeneral, name: "General", slug: "general", description: "Workspace home" },
      { id: SEED_IDS.spaceEngineering, name: "Engineering", slug: "engineering", description: "Design docs and runbooks" },
    ];
    const spaceIdBySlug = new Map<string, Uuid>();
    for (const sp of spaces) {
      const existingSpace = await client.queryOpt(
        Query.table("spaces").index("spaces_slug_key", KeyRange.eq([sp.slug]))
      );
      const spaceId = existingSpace ? (existingSpace.get("id") as Uuid) : sp.id;
      if (!existingSpace) {
        await client.insert(
          Insert.into("spaces")
            .columns(["id", "name", "slug", "description", "settings", "created_by", "created_at", "updated_at"])
            .values([spaceId, sp.name, sp.slug, sp.description, json({}), ownerId, now(), now()])
            .onConflictDoNothing()
        );
      }
      spaceIdBySlug.set(sp.slug, spaceId);
    }

    const generalId = spaceIdBySlug.get("general")!;
    const engId = spaceIdBySlug.get("engineering")!;

    await client.insert(
      Insert.into("workspace")
        .columns(["id", "name", "settings", "default_space_id", "created_at", "updated_at"])
        .values([1, "Demo Workspace", json({}), generalId, now(), now()])
        .onConflictDoNothing()
    );

    const memberships = [
      { id: SEED_IDS.spaceMemberOwnerGeneral, spaceId: generalId, userId: ownerId, groupId: null, role: "admin" },
      { id: SEED_IDS.spaceMemberGroupGeneral, spaceId: generalId, userId: null, groupId: everyoneId, role: "writer" },
      { id: SEED_IDS.spaceMemberOwnerEng, spaceId: engId, userId: ownerId, groupId: null, role: "admin" },
    ];
    for (const m of memberships) {
      await client.insert(
        Insert.into("space_members")
          .columns(["id", "space_id", "user_id", "group_id", "role", "added_by", "created_at"])
          .values([m.id, m.spaceId, m.userId, m.groupId, m.role, ownerId, now()])
          .onConflictDoNothing()
      );
    }

    const pages = [
      {
        id: SEED_IDS.pageWelcome,
        slugId: "SeedWelc01",
        spaceId: generalId,
        parentId: null,
        pos: "a0",
        title: "Welcome to Demo Workspace",
        md: "# Welcome\n\nThis workspace is pre-seeded for automated UI testing.\n\n- Edit pages\n- Search content\n- Organize nested docs\n",
      },
      {
        id: SEED_IDS.pageChecklist,
        slugId: "SeedChkl02",
        spaceId: generalId,
        parentId: SEED_IDS.pageWelcome,
        pos: "a0",
        title: "Release Checklist",
        md: "## Pre-release\n\n- [x] Run unit tests\n- [ ] Verify mobile viewport\n- [ ] Review search results\n",
      },
      {
        id: SEED_IDS.pageArchitecture,
        slugId: "SeedArch03",
        spaceId: engId,
        parentId: null,
        pos: "a0",
        title: "System Architecture",
        md: "# Architecture\n\nServices communicate over HTTP JSON APIs backed by `hoie-database`.\n",
      },
      {
        id: SEED_IDS.pageRunbook,
        slugId: "SeedRunb04",
        spaceId: engId,
        parentId: null,
        pos: "a1",
        title: "Incident Runbook",
        md: "## Triage Steps\n\n1. Check health endpoints.\n2. Inspect recent deploys.\n3. Verify database connectivity.\n",
      },
    ];

    let created = 0;
    for (const p of pages) {
      const doc = markdownToDoc(p.md);
      const res = await client.insert(
        Insert.into("pages")
          .columns([
            "id",
            "slug_id",
            "space_id",
            "parent_id",
            "position",
            "title",
            "content",
            "text_content",
            "doc_version",
            "creator_id",
            "last_editor_id",
            "contributor_ids",
            "created_at",
            "updated_at",
            "is_base",
          ])
          .values([
            p.id,
            p.slugId,
            p.spaceId,
            p.parentId,
            p.pos,
            p.title,
            json(doc),
            p.md,
            1,
            ownerId,
            ownerId,
            [ownerId],
            now(),
            now(),
            false,
          ])
          .onConflictDoNothing()
      );
      created += res.affected;
    }

    return { pages: created };
  } finally {
    await client.close();
  }
};

if (import.meta.main) {
  const databaseUrl = process.env.DATABASE_URL;
  if (!databaseUrl) {
    console.error("ERROR: DATABASE_URL is required (e.g. database://doc:pass@localhost:5454)");
    process.exit(2);
  }
  const { pages } = await seedDoc(databaseUrl);
  console.log(`Seeded doc mock data (${pages} new pages inserted).`);
}
