#!/usr/bin/env node
/* Real MySQL-protocol Prisma ORM compatibility suite for yasql. */
'use strict';

const fs = require('fs');
const { spawnSync } = require('child_process');
const { PrismaClient, Prisma } = require('@prisma/client');

const args = process.argv.slice(2);
let summaryPath = '';
for (let i = 0; i < args.length; i++) {
  if (args[i] === '--summary') summaryPath = args[++i];
}
if (!summaryPath) {
  console.error('usage: prisma_suite.cjs --summary <file>');
  process.exit(2);
}

let total = 0, passed = 0, failed = 0;
const failureCategories = {};

async function check(label, category, fn) {
  total++;
  try {
    await fn();
    passed++;
    console.log(`  ok   ${label}`);
  } catch (e) {
    failed++;
    failureCategories[category] = (failureCategories[category] || 0) + 1;
    console.log(`  FAIL ${label}: ${e && e.code ? e.code + ' ' : ''}${e && e.message ? e.message.split('\n')[0] : e}`);
  }
}

function assert(cond, msg) {
  if (!cond) throw new Error(msg || 'assertion failed');
}

(async () => {
  const prisma = new PrismaClient();
  try {
    await check('prisma db push creates schema over MySQL protocol', 'ddl', async () => {
      const r = spawnSync(process.env.PRISMA_BIN || 'prisma', [
        'db', 'push', '--force-reset', '--skip-generate',
        '--schema', process.env.PRISMA_SCHEMA, '--accept-data-loss',
      ], { env: process.env, encoding: 'utf8' });
      assert(r.status === 0, (r.stdout || '') + (r.stderr || ''));
    });

    await check('connection/auth basic query', 'connection', async () => {
      const rows = await prisma.$queryRawUnsafe('SELECT 1 AS ok, DATABASE() AS db, CURRENT_USER() AS cu');
      assert(rows.length === 1 && Number(rows[0].ok) === 1, `ok=${rows[0] && rows[0].ok}`);
      assert(rows[0].db === 'orm_prisma', 'db=' + rows[0].db);
      assert(String(rows[0].cu).startsWith('root'), 'current_user=' + rows[0].cu);
    });

    await check('schema introspection/reflection via prisma db pull --print', 'reflection', async () => {
      const r = spawnSync(process.env.PRISMA_BIN || 'prisma', [
        'db', 'pull', '--print', '--schema', process.env.PRISMA_SCHEMA,
      ], { env: process.env, encoding: 'utf8' });
      const out = (r.stdout || '') + (r.stderr || '');
      assert(r.status === 0, out);
      assert(out.includes('orm_prisma_user') && out.includes('orm_prisma_post'), 'models missing in introspection output');
      assert(out.includes('balance') && out.includes('createdAt'), 'columns missing in introspection output');
    });

    let user;
    await check('create user with Decimal/Boolean/DateTime/Bytes/NULL', 'crud', async () => {
      user = await prisma.user.create({
        data: {
          email: 'alice@example.com',
          name: 'Alice',
          balance: new Prisma.Decimal('12.34'),
          avatar: Buffer.from([0, 1, 255]),
        },
      });
      assert(user.id === 1, `id=${user.id}`);
      assert(user.active === true, `active=${user.active}`);
      assert(user.balance.toString() === '12.34', `balance=${user.balance}`);
      assert(Buffer.from(user.avatar).equals(Buffer.from([0, 1, 255])), 'avatar bytes');
      assert(user.createdAt instanceof Date, 'createdAt Date');
    });

    await check('create optional fields as NULL', 'crud', async () => {
      const u2 = await prisma.user.create({
        data: { email: 'noname@example.com', balance: new Prisma.Decimal('0.00') },
      });
      assert(u2.name === null, `name=${u2.name}`);
      assert(u2.avatar === null, 'avatar null');
    });

    let post;
    await check('create related record', 'relations', async () => {
      post = await prisma.post.create({
        data: { title: 'hello', body: 'world', userId: user.id },
      });
      assert(post.id === 1 && post.published === false, JSON.stringify(post));
    });

    await check('findUnique + include relation', 'relations', async () => {
      const u = await prisma.user.findUnique({ where: { id: user.id }, include: { posts: true } });
      assert(u && u.posts.length === 1 && u.posts[0].title === 'hello', 'include posts');
    });

    await check('findMany filter/contains + orderBy + take', 'query', async () => {
      await prisma.user.create({ data: { email: 'bob@example.com', name: 'Bob', balance: new Prisma.Decimal('5.00') } });
      const rows = await prisma.user.findMany({
        where: { name: { contains: 'b' } },
        orderBy: { id: 'desc' },
        take: 5,
      });
      assert(rows.length === 1 && rows[0].email === 'bob@example.com', JSON.stringify(rows));
    });

    await check('update + upsert', 'crud', async () => {
      const u = await prisma.user.update({ where: { email: 'alice@example.com' }, data: { name: 'Alice2' } });
      assert(u.name === 'Alice2', `name=${u.name}`);
      const up = await prisma.user.upsert({
        where: { email: 'carol@example.com' },
        update: { name: 'Carol2' },
        create: { email: 'carol@example.com', name: 'Carol', balance: new Prisma.Decimal('3.50') },
      });
      assert(up.name === 'Carol', `upsert create=${up.name}`);
    });

    await check('updateMany + deleteMany row counts', 'crud', async () => {
      const r1 = await prisma.post.updateMany({ where: { userId: user.id }, data: { published: true } });
      assert(r1.count === 1, `updateMany count=${r1.count}`);
      const r2 = await prisma.user.deleteMany({ where: { email: 'bob@example.com' } });
      assert(r2.count === 1, `deleteMany count=${r2.count}`);
    });

    await check('interactive transaction rollback', 'transaction', async () => {
      let threw = false;
      try {
        await prisma.$transaction(async (tx) => {
          await tx.user.create({ data: { email: 'rollback@example.com', balance: new Prisma.Decimal('1.00') } });
          throw new Error('rollback-me');
        });
      } catch (_) {
        threw = true;
      }
      assert(threw, 'expected transaction error');
      const n = await prisma.user.count({ where: { email: 'rollback@example.com' } });
      assert(n === 0, `rolled-back row count=${n}`);
    });

    await check('unique conflict maps to P2002', 'errors', async () => {
      let code = '';
      try {
        await prisma.user.create({ data: { email: 'alice@example.com', balance: new Prisma.Decimal('1.00') } });
      } catch (e) {
        code = e.code || '';
      }
      assert(code === 'P2002', `code=${code}`);
    });

    await check('foreign key violation maps to P2003', 'constraints', async () => {
      let code = '';
      try {
        await prisma.post.create({ data: { title: 'orphan', userId: 99999 } });
      } catch (e) {
        code = e.code || '';
      }
      assert(code === 'P2003', `code=${code}`);
    });

    await check('aggregate count', 'query', async () => {
      const agg = await prisma.user.aggregate({ _count: { _all: true }, _sum: { balance: true } });
      assert(agg._count._all >= 2, JSON.stringify(agg));
      assert(agg._sum.balance !== null, 'sum balance');
    });

    await check('raw query and raw execute', 'raw', async () => {
      const rows = await prisma.$queryRawUnsafe('SELECT email FROM orm_prisma_user WHERE email = ?', 'alice@example.com');
      assert(rows.length === 1 && rows[0].email === 'alice@example.com', JSON.stringify(rows));
      const n = await prisma.$executeRawUnsafe("UPDATE orm_prisma_user SET name = 'Alice3' WHERE email = ?", 'alice@example.com');
      assert(n === 1, `executeRaw count=${n}`);
    });

    await check('cascade relation via raw delete + server survives errors', 'constraints', async () => {
      const u = await prisma.user.findUnique({ where: { email: 'carol@example.com' } });
      await prisma.$executeRawUnsafe('DELETE FROM orm_prisma_user WHERE email = ?', 'carol@example.com');
      assert(u !== null, 'carol existed');
      let failedRaw = false;
      try {
        await prisma.$queryRawUnsafe('SELECT * FROM no_such_table_prisma');
      } catch (_) {
        failedRaw = true;
      }
      assert(failedRaw, 'missing table should fail');
      const n = await prisma.user.count();
      assert(n >= 1, `session alive count=${n}`);
    });

    await check('delete cascades child rows', 'relations', async () => {
      await prisma.user.delete({ where: { email: 'alice@example.com' } });
      const n = await prisma.post.count({ where: { userId: user.id } });
      assert(n === 0, `cascade posts=${n}`);
    });
  } catch (e) {
    total++;
    failed++;
    failureCategories['setup'] = (failureCategories['setup'] || 0) + 1;
    console.log(`  FAIL unexpected setup error: ${e && e.stack ? e.stack : e}`);
  } finally {
    try { await prisma.$disconnect(); } catch (_) {}
  }
  const summary = { total, passed, failed, skipped: 0, failure_categories: failureCategories, skip_details: [] };
  fs.writeFileSync(summaryPath, JSON.stringify(summary, null, 2) + '\n');
  console.log(`Prisma ORM gate: passed=${passed}/${total} failed=${failed}`);
  process.exit(failed === 0 ? 0 : 1);
})();
