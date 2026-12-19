import jakarta.persistence.Column;
import jakarta.persistence.Entity;
import jakarta.persistence.FetchType;
import jakarta.persistence.ForeignKey;
import jakarta.persistence.GeneratedValue;
import jakarta.persistence.GenerationType;
import jakarta.persistence.Id;
import jakarta.persistence.Index;
import jakarta.persistence.JoinColumn;
import jakarta.persistence.Lob;
import jakarta.persistence.ManyToOne;
import jakarta.persistence.OneToMany;
import jakarta.persistence.Table;
import jakarta.persistence.UniqueConstraint;
import jakarta.persistence.CascadeType;
import java.math.BigDecimal;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.sql.DatabaseMetaData;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.time.LocalDateTime;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.hibernate.Session;
import org.hibernate.SessionFactory;
import org.hibernate.Transaction;
import org.hibernate.cfg.Configuration;
import org.hibernate.exception.ConstraintViolationException;

public class OrmHibernateSuite {
    static int total = 0, passed = 0, failed = 0;
    static final Map<String, Integer> cats = new LinkedHashMap<>();

    interface Cmd { void run() throws Exception; }

    static void check(String label, String category, Cmd cmd) {
        total++;
        try {
            cmd.run();
            passed++;
            System.out.println("  ok   " + label);
        } catch (Throwable t) {
            failed++;
            cats.merge(category, 1, Integer::sum);
            Throwable root = t;
            while (root.getCause() != null && root.getCause() != root) root = root.getCause();
            System.out.println("  FAIL " + label + ": " + t.getClass().getSimpleName() + ": " + t.getMessage()
                    + (root != t ? " / " + root : ""));
        }
    }

    static void ensure(boolean cond, String msg) {
        if (!cond) throw new RuntimeException(msg);
    }

    static Integer sqlErrorCode(Throwable t) {
        Throwable root = t;
        while (root != null) {
            if (root instanceof SQLException se) return se.getErrorCode();
            if (root.getCause() == root) break;
            root = root.getCause();
        }
        return null;
    }

    @Entity(name = "User")
    @Table(name = "orm_hib_users",
        uniqueConstraints = @UniqueConstraint(name = "uni_orm_hib_users_email", columnNames = "email"),
        indexes = @Index(name = "ix_orm_hib_users_name", columnList = "name"))
    public static class User {
        @Id
        @GeneratedValue(strategy = GenerationType.IDENTITY)
        public Integer id;
        @Column(nullable = false, length = 120)
        public String email;
        @Column(length = 80)
        public String name;
        @Column(nullable = false)
        public boolean active = true;
        @Column(nullable = false, precision = 12, scale = 2)
        public BigDecimal balance;
        @Column(name = "created_at")
        public LocalDateTime createdAt;
        @Lob
        public byte[] avatar;
        @OneToMany(mappedBy = "user", cascade = CascadeType.ALL, orphanRemoval = true)
        public List<Post> posts = new ArrayList<>();

        public String getName() { return name; }
        public List<Post> getPosts() { return posts; }
    }

    @Entity(name = "Post")
    @Table(name = "orm_hib_posts",
        uniqueConstraints = @UniqueConstraint(name = "uni_orm_hib_posts_user_title", columnNames = {"user_id", "title"}),
        indexes = @Index(name = "ix_orm_hib_posts_title", columnList = "title"))
    public static class Post {
        @Id
        @GeneratedValue(strategy = GenerationType.IDENTITY)
        public Integer id;
        @Column(nullable = false, length = 160)
        public String title;
        @Lob
        public String body;
        @Column(nullable = false)
        public boolean published = false;
        @ManyToOne(fetch = FetchType.LAZY, optional = false)
        @JoinColumn(name = "user_id", nullable = false,
            foreignKey = @ForeignKey(name = "fk_orm_hib_posts_user"))
        @org.hibernate.annotations.OnDelete(action = org.hibernate.annotations.OnDeleteAction.CASCADE)
        public User user;

        public void setUser(User u) { this.user = u; if (u != null && !u.posts.contains(this)) u.posts.add(this); }
        public User getUser() { return user; }
    }

    static SessionFactory buildFactory(int port) {
        Configuration cfg = new Configuration();
        cfg.setProperty("hibernate.connection.driver_class", "com.mysql.cj.jdbc.Driver");
        cfg.setProperty("hibernate.connection.url",
                "jdbc:mysql://127.0.0.1:" + port + "/orm_hibernate?useSSL=false&allowPublicKeyRetrieval=true&characterEncoding=utf8&serverTimezone=UTC");
        cfg.setProperty("hibernate.connection.username", "root");
        cfg.setProperty("hibernate.connection.password", "");
        cfg.setProperty("hibernate.dialect", "org.hibernate.dialect.MySQLDialect");
        cfg.setProperty("hibernate.hbm2ddl.auto", "create");
        cfg.setProperty("hibernate.show_sql", System.getenv().getOrDefault("HIB_SHOW_SQL", "false"));
        cfg.setProperty("hibernate.format_sql", "false");
        cfg.addAnnotatedClass(User.class);
        cfg.addAnnotatedClass(Post.class);
        return cfg.buildSessionFactory();
    }

    public static void main(String[] args) throws Exception {
        int port = 3315;
        String summaryPath = null;
        for (int i = 0; i < args.length; i++) {
            if (args[i].equals("--port") && i + 1 < args.length) port = Integer.parseInt(args[++i]);
            if (args[i].equals("--summary") && i + 1 < args.length) summaryPath = args[++i];
        }
        if (summaryPath == null) {
            System.err.println("usage: OrmHibernateSuite --summary <file>");
            System.exit(2);
        }
        final int dbPort = port;
        SessionFactory sf = null;
        try {
            final SessionFactory[] holder = new SessionFactory[1];
            check("Hibernate bootstrap + schema create", "ddl", () -> {
                holder[0] = buildFactory(dbPort);
                try (Session s = holder[0].openSession()) {
                    Object n = s.createNativeQuery("SELECT 42", Integer.class).getSingleResult();
                    ensure(((Number) n).intValue() == 42, "select 42=" + n);
                }
                Object tblCount = holder[0].openSession().createNativeQuery(
                    "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 'orm_hibernate' AND table_name IN ('orm_hib_users','orm_hib_posts')", Long.class).getSingleResult();
                ensure(((Number) tblCount).intValue() == 2, "tables=" + tblCount);
            });
            sf = holder[0];
            if (sf == null) throw new RuntimeException("session factory failed");
            final SessionFactory factory = sf;

            check("JDBC DatabaseMetaData reflection (columns/PK/FK/indexes)", "reflection", () -> {
                try (Session s = factory.openSession()) {
                    int[] counts = s.doReturningWork(conn -> {
                        DatabaseMetaData md = conn.getMetaData();
                        int cols = 0, pks = 0, fks = 0, idx = 0;
                        try (ResultSet rs = md.getColumns(null, "orm_hibernate", "orm_hib_users", null)) {
                            while (rs.next()) cols++;
                        }
                        try (ResultSet rs = md.getPrimaryKeys(null, "orm_hibernate", "orm_hib_users")) {
                            while (rs.next()) pks++;
                        }
                        try (ResultSet rs = md.getImportedKeys(null, "orm_hibernate", "orm_hib_posts")) {
                            while (rs.next()) fks++;
                        }
                        try (ResultSet rs = md.getIndexInfo(null, "orm_hibernate", "orm_hib_posts", false, false)) {
                            while (rs.next()) idx++;
                        }
                        return new int[]{cols, pks, fks, idx};
                    });
                    ensure(counts[0] == 7, "reflected columns=" + counts[0]);
                    ensure(counts[1] == 1, "reflected PK columns=" + counts[1]);
                    ensure(counts[2] >= 1, "reflected FK columns=" + counts[2]);
                    ensure(counts[3] >= 1, "reflected index rows=" + counts[3]);
                }
            });

            final int uid;
            final byte[] blob = new byte[256];
            for (int i = 0; i < 256; i++) blob[i] = (byte) i;
            User[] savedUser = new User[1];
            check("persist typed entity (DECIMAL/boolean/datetime/BLOB/NULL)", "crud", () -> {
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    User u = new User();
                    u.email = "alice@example.com";
                    u.name = "Alice";
                    u.active = true;
                    u.balance = new BigDecimal("12.34");
                    u.createdAt = LocalDateTime.of(2026, 1, 2, 3, 4, 5);
                    u.avatar = blob;
                    s.persist(u);
                    tx.commit();
                    ensure(u.id == 1, "id=" + u.id);
                    savedUser[0] = u;
                }
            });
            final Integer userId = savedUser[0] == null ? 1 : savedUser[0].id;

            check("optional fields as NULL", "crud", () -> {
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    User u = new User();
                    u.email = "null@example.com";
                    u.name = null;
                    u.balance = BigDecimal.ZERO;
                    u.createdAt = null;
                    u.avatar = null;
                    s.persist(u);
                    tx.commit();
                    ensure(u.name == null && u.createdAt == null && u.avatar == null, "optional fields");
                }
            });

            check("get + typed field roundtrip", "crud", () -> {
                try (Session s = factory.openSession()) {
                    User u = s.get(User.class, userId);
                    ensure(u != null, "user missing");
                    ensure("Alice".equals(u.name), "name=" + u.name);
                    ensure(new BigDecimal("12.34").compareTo(u.balance) == 0, "balance=" + u.balance);
                    ensure(u.active, "active=" + u.active);
                    ensure(LocalDateTime.of(2026, 1, 2, 3, 4, 5).equals(u.createdAt), "createdAt=" + u.createdAt);
                    ensure(Arrays.equals(blob, u.avatar), "avatar bytes differ");
                }
            });

            check("dirty checking update", "crud", () -> {
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    User u = s.get(User.class, userId);
                    u.name = "Alice2";
                    u.balance = new BigDecimal("20.50");
                    tx.commit();
                }
                try (Session s = factory.openSession()) {
                    User u = s.get(User.class, userId);
                    ensure("Alice2".equals(u.name), "name=" + u.name);
                    ensure(new BigDecimal("20.50").compareTo(u.balance) == 0, "balance=" + u.balance);
                }
            });

            check("HQL where/orderBy/pagination", "query", () -> {
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    User bob = new User();
                    bob.email = "bob@example.com";
                    bob.name = "Bob";
                    bob.balance = new BigDecimal("5.00");
                    s.persist(bob);
                    tx.commit();
                }
                try (Session s = factory.openSession()) {
                    List<User> rows = s.createQuery("from User where name like :p order by id desc", User.class)
                        .setParameter("p", "%o%")
                        .setMaxResults(5)
                        .getResultList();
                    ensure(rows.size() == 1 && "bob@example.com".equals(rows.get(0).email), "rows=" + rows.size());
                    long cnt = s.createQuery("select count(u) from User u", Long.class).getSingleResult();
                    ensure(cnt == 3, "count=" + cnt);
                }
            });

            final Integer[] postId = new Integer[1];
            check("relation persist + lazy/eager load", "relations", () -> {
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    User u = s.get(User.class, userId);
                    Post p = new Post();
                    p.title = "hello";
                    p.body = "world";
                    p.setUser(u);
                    s.persist(p);
                    tx.commit();
                    ensure(p.id != null, "post id null");
                    postId[0] = p.id;
                }
                try (Session s = factory.openSession()) {
                    Post p = s.get(Post.class, postId[0]);
                    ensure(p != null && "hello".equals(p.title) && p.body != null && p.body.contains("world"), "post fields");
                    User u = p.getUser();
                    ensure(u != null, "lazy user proxy missing");
                    ensure("Alice2".equals(u.getName()), "lazy user=" + u.getName());
                    User owner = s.get(User.class, userId);
                    List<Post> ownerPosts = owner.getPosts();
                    ensure(ownerPosts.size() == 1 && "hello".equals(ownerPosts.get(0).title), "posts size=" + ownerPosts.size());
                }
                try (Session s = factory.openSession()) {
                    List<Post> posts = s.createQuery("select p from Post p join fetch p.user where p.id = :id", Post.class)
                        .setParameter("id", postId[0]).getResultList();
                    ensure(posts.size() == 1 && "Alice2".equals(posts.get(0).getUser().getName()), "join fetch");
                }
            });

            check("transaction rollback", "transaction", () -> {
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    User u = new User();
                    u.email = "rollback@example.com";
                    u.balance = new BigDecimal("1.00");
                    s.persist(u);
                    tx.rollback();
                }
                try (Session s = factory.openSession()) {
                    long n = s.createQuery("select count(u) from User u where u.email = :e", Long.class)
                        .setParameter("e", "rollback@example.com").getSingleResult();
                    ensure(n == 0, "rolled-back count=" + n);
                }
            });

            check("native SQL update/query", "raw", () -> {
                int n;
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    n = s.createNativeMutationQuery("UPDATE orm_hib_users SET name = 'Alice3' WHERE email = 'alice@example.com'").executeUpdate();
                    tx.commit();
                }
                ensure(n == 1, "update count=" + n);
                try (Session s = factory.openSession()) {
                    String name = (String) s.createNativeQuery("SELECT name FROM orm_hib_users WHERE email = 'alice@example.com'", String.class).getSingleResult();
                    ensure("Alice3".equals(name), "native name=" + name);
                }
            });

            check("aggregate query + unique constraint violation 1062", "errors", () -> {
                try (Session s = factory.openSession()) {
                    long cnt = s.createQuery("select count(u) from User u", Long.class).getSingleResult();
                    ensure(cnt == 3, "count=" + cnt);
                }
                Throwable caught = null;
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    try {
                        User dup = new User();
                        dup.email = "alice@example.com";
                        dup.balance = new BigDecimal("1.00");
                        s.persist(dup);
                        tx.commit();
                    } catch (Throwable e) {
                        caught = e;
                        try { if (tx.isActive()) tx.rollback(); } catch (Throwable ignored) {}
                    }
                }
                ensure(caught != null, "duplicate insert succeeded");
                ensure(Integer.valueOf(1062).equals(sqlErrorCode(caught)), "errno=" + sqlErrorCode(caught));
                try (Session s = factory.openSession()) {
                    Object n = s.createNativeQuery("SELECT 7", Integer.class).getSingleResult();
                    ensure(((Number) n).intValue() == 7, "session recovery");
                }
            });

            check("foreign key violation 1452", "constraints", () -> {
                Throwable caught = null;
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    try {
                        s.createNativeMutationQuery("INSERT INTO orm_hib_posts (title, body, published, user_id) VALUES ('orphan', NULL, false, 99999)").executeUpdate();
                        tx.commit();
                    } catch (Throwable e) {
                        caught = e;
                        try { if (tx.isActive()) tx.rollback(); } catch (Throwable ignored) {}
                    }
                }
                ensure(caught != null, "orphan post insert succeeded");
                ensure(Integer.valueOf(1452).equals(sqlErrorCode(caught)), "errno=" + sqlErrorCode(caught));
            });

            check("missing table error 1146 and recovery", "errors", () -> {
                try (Session s = factory.openSession()) {
                    try {
                        s.createNativeQuery("SELECT * FROM no_such_table_hibernate", Object.class).getResultList();
                        throw new RuntimeException("missing table query succeeded");
                    } catch (Throwable e) {
                        ensure(Integer.valueOf(1146).equals(sqlErrorCode(e)), "errno=" + sqlErrorCode(e));
                    }
                    Object n = s.createNativeQuery("SELECT 9", Integer.class).getSingleResult();
                    ensure(((Number) n).intValue() == 9, "session recovery");
                }
            });

            check("DB cascade delete + relation cleanup", "relations", () -> {
                try (Session s = factory.openSession()) {
                    Transaction tx = s.beginTransaction();
                    s.createNativeMutationQuery("DELETE FROM orm_hib_users WHERE email = 'alice@example.com'").executeUpdate();
                    tx.commit();
                }
                try (Session s = factory.openSession()) {
                    long posts = s.createQuery("select count(p) from Post p", Long.class).getSingleResult();
                    ensure(posts == 0, "posts after cascade=" + posts);
                }
            });
        } catch (Throwable e) {
            total++;
            failed++;
            cats.merge("setup", 1, Integer::sum);
            System.out.println("  FAIL unexpected setup: " + e);
        } finally {
            if (sf != null) {
                try { sf.close(); } catch (Throwable ignored) {}
            }
        }

        StringBuilder json = new StringBuilder();
        json.append("{\n  \"total\": ").append(total)
            .append(",\n  \"passed\": ").append(passed)
            .append(",\n  \"failed\": ").append(failed)
            .append(",\n  \"skipped\": 0,\n  \"failure_categories\": {");
        boolean first = true;
        for (Map.Entry<String, Integer> e : cats.entrySet()) {
            if (!first) json.append(",");
            first = false;
            json.append("\"").append(e.getKey()).append("\":").append(e.getValue());
        }
        json.append("},\n  \"skip_details\": []\n}\n");
        Files.writeString(Path.of(summaryPath), json.toString(), StandardCharsets.UTF_8);
        System.out.println("Hibernate ORM gate: passed=" + passed + "/" + total + " failed=" + failed);
        System.exit(failed == 0 ? 0 : 1);
    }
}
