<?php
// Real MySQL-protocol Laravel Eloquent compatibility suite for yasql.
declare(strict_types=1);

$vars = [];
for ($i = 1; $i < $argc; $i++) {
    if ($argv[$i] === '--summary' && isset($argv[$i + 1])) {
        $vars['summary'] = $argv[++$i];
    }
}
$summaryPath = $vars['summary'] ?? getenv('ORM_SUMMARY');
if (!$summaryPath) {
    fwrite(STDERR, "usage: laravel_suite.php --summary <file>\n");
    exit(2);
}

require getenv('ORM_VENDOR') . '/autoload.php';

use Illuminate\Database\Capsule\Manager as Capsule;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\QueryException;
use Illuminate\Database\Schema\Blueprint;

class OrmUser extends Model {
    protected $table = 'orm_laravel_users';
    public $timestamps = false;
    protected $guarded = [];
    public function posts() {
        return $this->hasMany(OrmPost::class, 'user_id');
    }
}

class OrmPost extends Model {
    protected $table = 'orm_laravel_posts';
    public $timestamps = false;
    protected $guarded = [];
    public function user() {
        return $this->belongsTo(OrmUser::class, 'user_id');
    }
}

$port = (int)(getenv('ORM_PORT') ?: 3314);
$capsule = new Capsule;
$capsule->addConnection([
    'driver' => 'mysql',
    'host' => '127.0.0.1',
    'port' => $port,
    'database' => 'orm_laravel',
    'username' => 'root',
    'password' => '',
    'charset' => 'utf8mb4',
    'collation' => 'utf8mb4_unicode_ci',
    'prefix' => '',
]);
$capsule->setAsGlobal();
$capsule->bootEloquent();
$conn = $capsule->getConnection();
$schema = $conn->getSchemaBuilder();

$total = 0;
$passed = 0;
$failed = 0;
$failureCategories = [];

function checkCase(string $label, string $category, callable $fn): void {
    global $total, $passed, $failed, $failureCategories;
    $total++;
    try {
        $fn();
        $passed++;
        echo "  ok   {$label}\n";
    } catch (Throwable $e) {
        $failed++;
        $failureCategories[$category] = ($failureCategories[$category] ?? 0) + 1;
        echo "  FAIL {$label}: " . get_class($e) . ': ' . $e->getMessage() . "\n";
    }
}

function ensure(bool $cond, string $msg = 'assertion failed'): void {
    if (!$cond) {
        throw new RuntimeException($msg);
    }
}

function dbErrno(Throwable $e): ?int {
    $info = null;
    if (property_exists($e, 'errorInfo') && is_array($e->errorInfo)) {
        $info = $e->errorInfo;
    } elseif ($e->getPrevious() !== null && property_exists($e->getPrevious(), 'errorInfo') && is_array($e->getPrevious()->errorInfo)) {
        $info = $e->getPrevious()->errorInfo;
    }
    return isset($info[1]) ? (int)$info[1] : null;
}

try {
    checkCase('connection select', 'connection', function () use ($conn) {
        $row = $conn->selectOne('SELECT 42 AS x');
        ensure((int)$row->x === 42, 'select 42');
    });

    checkCase('schema create tables / columns / FK / indexes', 'ddl', function () use ($schema, $conn) {
        $schema->dropIfExists('orm_laravel_posts');
        $schema->dropIfExists('orm_laravel_users');
        $schema->create('orm_laravel_users', function (Blueprint $t) {
            $t->increments('id');
            $t->string('email', 120)->unique();
            $t->string('name', 80)->nullable();
            $t->boolean('active')->default(true);
            $t->decimal('balance', 12, 2);
            $t->dateTime('created_at', 3)->nullable();
            $t->binary('avatar')->nullable();
        });
        $schema->create('orm_laravel_posts', function (Blueprint $t) {
            $t->increments('id');
            $t->string('title', 160);
            $t->text('body')->nullable();
            $t->boolean('published')->default(false);
            $t->unsignedInteger('user_id');
            $t->foreign('user_id')->references('id')->on('orm_laravel_users')->onDelete('cascade');
            $t->unique(['user_id', 'title']);
            $t->index('title');
        });
        ensure($schema->hasTable('orm_laravel_users'), 'users table exists');
        ensure($schema->hasTable('orm_laravel_posts'), 'posts table exists');
        ensure($schema->hasColumn('orm_laravel_users', 'email'), 'email column exists');
        $row = $conn->selectOne("SELECT COUNT(*) AS n FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = 'orm_laravel_users'");
        ensure((int)$row->n === 7, 'column count=' . $row->n);
    });

    $user = null;
    checkCase('Eloquent create with Decimal/Boolean/DateTime/BLOB/NULL', 'eloquent', function () use (&$user) {
        $user = OrmUser::create([
            'email' => 'alice@example.com',
            'name' => 'Alice',
            'active' => true,
            'balance' => '12.34',
            'created_at' => '2026-01-02 03:04:05',
            'avatar' => "a\x00\xff",
        ]);
        ensure($user->id === 1, 'id=' . $user->id);
        ensure($user->active === true || $user->active === 1, 'active=' . var_export($user->active, true));
        ensure((string)$user->balance === '12.34', 'balance=' . $user->balance);
        ensure($user->name === 'Alice', 'name=' . $user->name);
    });

    checkCase('Eloquent optional fields as NULL', 'eloquent', function () {
        $u = OrmUser::create(['email' => 'null@example.com', 'balance' => '0.00']);
        ensure($u->name === null, 'name not null');
        ensure($u->created_at === null, 'created_at not null');
    });

    $post = null;
    checkCase('Eloquent relation create', 'relations', function () use (&$user, &$post) {
        $post = $user->posts()->create(['title' => 'hello', 'body' => 'world']);
        ensure($post->id === 1, 'post id=' . $post->id);
        ensure($post->user_id === $user->id, 'post user_id');
    });

    checkCase('Eloquent eager load belongsTo/hasMany', 'relations', function () use ($user) {
        $loaded = OrmUser::with('posts')->find($user->id);
        ensure($loaded !== null && count($loaded->posts) === 1, 'posts count');
        ensure($loaded->posts[0]->title === 'hello', 'post title');
        $p = OrmPost::with('user')->find(1);
        ensure($p !== null && $p->user !== null && $p->user->email === 'alice@example.com', 'belongsTo user');
    });

    checkCase('Eloquent query where/orderBy/first/get/count', 'query', function () use ($user) {
        OrmUser::create(['email' => 'bob@example.com', 'name' => 'Bob', 'balance' => '5.00']);
        $got = OrmUser::where('name', 'like', '%o%')->orderBy('id', 'desc')->get();
        ensure(count($got) === 1 && $got[0]->email === 'bob@example.com', 'filtered rows');
        $first = OrmUser::where('email', 'alice@example.com')->first();
        ensure($first !== null && $first->id === $user->id, 'first');
        ensure(OrmUser::count() === 3, 'count');
    });

    checkCase('Eloquent update/save', 'eloquent', function () use ($user) {
        $user->name = 'Alice2';
        $user->save();
        ensure(OrmUser::find($user->id)->name === 'Alice2', 'saved name');
        $n = OrmUser::where('email', 'null@example.com')->update(['name' => 'Changed']);
        ensure($n === 1, 'update count=' . $n);
    });

    checkCase('query builder join + aggregate', 'query', function () use ($conn, $user) {
        $rows = $conn->table('orm_laravel_users as u')
            ->join('orm_laravel_posts as p', 'p.user_id', '=', 'u.id')
            ->where('u.id', $user->id)
            ->select('u.email', 'p.title')
            ->orderBy('p.id')
            ->get();
        ensure(count($rows) === 1 && $rows[0]->title === 'hello', 'join rows');
        $agg = $conn->table('orm_laravel_posts')->selectRaw('COUNT(*) AS c')->first();
        ensure((int)$agg->c === 1, 'aggregate count');
    });

    checkCase('transaction rollback', 'transaction', function () {
        try {
            $GLOBALS['conn']->transaction(function () {
                OrmUser::create(['email' => 'rollback@example.com', 'balance' => '1.00']);
                throw new RuntimeException('rollback-me');
            });
            throw new RuntimeException('transaction did not throw');
        } catch (RuntimeException $e) {
            ensure($e->getMessage() === 'rollback-me', 'unexpected exception: ' . $e->getMessage());
        }
        ensure(OrmUser::where('email', 'rollback@example.com')->count() === 0, 'rollback row exists');
    });

    checkCase('nested transaction SAVEPOINT rollback', 'transaction', function () use ($conn) {
        $conn->transaction(function () use ($conn) {
            OrmUser::create(['email' => 'sp_outer@example.com', 'balance' => '1.00']);
            try {
                $conn->transaction(function () {
                    OrmUser::create(['email' => 'sp_inner@example.com', 'balance' => '2.00']);
                    throw new RuntimeException('inner rollback');
                });
            } catch (RuntimeException $e) {
                ensure($e->getMessage() === 'inner rollback', 'inner error');
            }
            OrmUser::create(['email' => 'sp_after@example.com', 'balance' => '3.00']);
        });
        $rows = OrmUser::where('email', 'like', 'sp_%')->orderBy('email')->pluck('email')->all();
        ensure($rows === ['sp_after@example.com', 'sp_outer@example.com'], 'savepoint rows=' . json_encode($rows));
    });

    checkCase('upsert compiles ON DUPLICATE KEY UPDATE', 'dml', function () use ($conn) {
        $conn->table('orm_laravel_users')->upsert(
            [['email' => 'alice@example.com', 'name' => 'AliceUpsert', 'balance' => '12.34', 'active' => 1]],
            ['email'],
            ['name']
        );
        ensure(OrmUser::where('email', 'alice@example.com')->first()->name === 'AliceUpsert', 'upsert update');
    });

    checkCase('unique violation errno 1062', 'constraints', function () use ($conn) {
        try {
            $conn->table('orm_laravel_users')->insert([
                'email' => 'alice@example.com', 'balance' => '1.00', 'active' => 1,
            ]);
            throw new RuntimeException('duplicate insert succeeded');
        } catch (QueryException $e) {
            ensure(dbErrno($e) === 1062, 'errno=' . var_export(dbErrno($e), true));
        }
    });

    checkCase('foreign key violation errno 1452', 'constraints', function () use ($conn) {
        try {
            $conn->table('orm_laravel_posts')->insert([
                'title' => 'orphan', 'user_id' => 99999, 'published' => 0,
            ]);
            throw new RuntimeException('orphan post insert succeeded');
        } catch (QueryException $e) {
            ensure(dbErrno($e) === 1452, 'errno=' . var_export(dbErrno($e), true));
        }
    });

    checkCase('missing table errno 1146 and connection recovery', 'errors', function () use ($conn) {
        try {
            $conn->select('SELECT * FROM no_such_table_laravel');
            throw new RuntimeException('missing table query succeeded');
        } catch (QueryException $e) {
            ensure(dbErrno($e) === 1146, 'errno=' . var_export(dbErrno($e), true));
        }
        $row = $conn->selectOne('SELECT 7 AS x');
        ensure((int)$row->x === 7, 'connection not recovered');
    });

    checkCase('cascade delete through Eloquent', 'relations', function () use ($user) {
        $user->delete();
        ensure(OrmPost::where('user_id', $user->id)->count() === 0, 'post not cascaded');
    });

    checkCase('schema dropIfExists cleanup', 'ddl', function () use ($schema) {
        $schema->dropIfExists('orm_laravel_posts');
        $schema->dropIfExists('orm_laravel_users');
        ensure(!$schema->hasTable('orm_laravel_users'), 'users table still exists');
    });
} catch (Throwable $e) {
    $total++;
    $failed++;
    $failureCategories['setup'] = ($failureCategories['setup'] ?? 0) + 1;
    echo "  FAIL unexpected setup: " . get_class($e) . ': ' . $e->getMessage() . "\n";
}

ksort($failureCategories);
$summary = [
    'total' => $total,
    'passed' => $passed,
    'failed' => $failed,
    'skipped' => 0,
    'failure_categories' => (object)$failureCategories,
    'skip_details' => [],
];
file_put_contents($summaryPath, json_encode($summary, JSON_PRETTY_PRINT) . "\n");
echo "Laravel ORM gate: passed={$passed}/{$total} failed={$failed}\n";
exit($failed === 0 ? 0 : 1);
