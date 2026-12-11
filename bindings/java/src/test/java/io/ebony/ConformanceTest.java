package io.ebony;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;

/**
 * 跨语言一致性测试（Java 侧执行器）。
 *
 * <p>唯一事实源是 {@code capi/conformance/scenarios.json} —— 与 Rust
 * ({@code ebony/tests/capi_conformance.rs})、Go ({@code bindings/go/conformance_test.go})、
 * Python ({@code bindings/python/tests/test_conformance.py}) <b>跑同一份文件、
 * 同一组断言</b>。任何一边行为漂移都会立刻失败。
 *
 * <p>运行（Java 21 需要 {@code --enable-preview}；Java 22+ 不需要）：
 *
 * <pre>
 * javac --release 21 --enable-preview -d /tmp/jb \
 *     $(find bindings/java/src -name '*.java')
 * java --enable-preview -cp /tmp/jb io.ebony.ConformanceTest
 * </pre>
 */
public final class ConformanceTest {

  private static int failures = 0;
  private static int checks = 0;

  public static void main(String[] args) throws Exception {
    Path scenarios =
        args.length > 0
            ? Paths.get(args[0])
            : Paths.get("capi", "conformance", "scenarios.json");
    if (!Files.exists(scenarios)) {
      System.err.println("找不到场景文件：" + scenarios.toAbsolutePath());
      System.exit(2);
    }

    Ebony eb = Ebony.load();
    System.out.printf("ABI=%d 引擎=%s%n", eb.abiVersion(), eb.engineVersion());
    check(eb.abiVersion() == Ebony.ABI_VERSION, "ABI 版本应为 " + Ebony.ABI_VERSION);

    @SuppressWarnings("unchecked")
    Map<String, Object> suite =
        (Map<String, Object>) MiniJson.parse(Files.readString(scenarios, StandardCharsets.UTF_8));
    check(num(suite, "version") == 1L, "场景文件版本应为 1");

    @SuppressWarnings("unchecked")
    List<Object> list = (List<Object>) suite.get("scenarios");
    check(list != null && !list.isEmpty(), "场景不能为空");

    for (Object o : list) {
      @SuppressWarnings("unchecked")
      Map<String, Object> sc = (Map<String, Object>) o;
      String name = str(sc, "name");
      Path dir = Files.createTempDirectory("ebony-java-");
      try {
        runScenario(eb, dir, sc);
        System.out.println("  PASS " + name);
      } catch (AssertionError e) {
        failures++;
        System.out.println("  FAIL " + name + "：" + e.getMessage());
      } finally {
        deleteRecursively(dir);
      }
    }

    robustness(eb);

    System.out.printf("%n共 %d 项检查，失败 %d 项%n", checks, failures);
    if (failures != 0) {
      System.exit(1);
    }
    System.out.println("Java 一致性测试通过");
  }

  // ------------------------------------------------------------ 场景执行

  private static void runScenario(Ebony eb, Path dir, Map<String, Object> sc) {
    @SuppressWarnings("unchecked")
    List<Object> steps = (List<Object>) sc.get("steps");
    try (Ebony.DB db = eb.open(dir.toString())) {
      for (int i = 0; i < steps.size(); i++) {
        @SuppressWarnings("unchecked")
        Map<String, Object> st = (Map<String, Object>) steps.get(i);
        String ctx = "第 " + i + " 步 " + str(st, "op");
        switch (str(st, "op")) {
          case "put":
            db.put(bytes(str(st, "key")), genValue(st));
            break;

          case "delete":
            db.delete(bytes(str(st, "key")));
            break;

          case "get":
            {
              byte[] got = db.get(bytes(str(st, "key")));
              boolean wantFound = bool(st, "expect_found");
              check(got != null == wantFound, ctx + "：命中期望不符（got=" + describe(got) + "）");
              if (wantFound) {
                check(
                    Arrays.equals(got, genValue(st)),
                    ctx + "：值不符（got " + (got == null ? "null" : got.length + "B") + "）");
              }
            }
            break;

          case "batch":
            {
              @SuppressWarnings("unchecked")
              List<Object> raw = (List<Object>) st.get("ops");
              List<Ebony.Op> ops = new ArrayList<>(raw.size());
              for (Object ro : raw) {
                @SuppressWarnings("unchecked")
                Map<String, Object> o = (Map<String, Object>) ro;
                ops.add(
                    new Ebony.Op(
                        bytes(str(o, "key")),
                        genValue(o),
                        Boolean.TRUE.equals(o.get("delete"))));
              }
              db.writeBatch(ops);
            }
            break;

          case "multiget":
            {
              @SuppressWarnings("unchecked")
              List<Object> rawKeys = (List<Object>) st.get("keys");
              List<byte[]> keys = new ArrayList<>(rawKeys.size());
              for (Object k : rawKeys) {
                keys.add(bytes((String) k));
              }
              List<byte[]> got = db.multiGet(keys);
              @SuppressWarnings("unchecked")
              List<Object> found = (List<Object>) st.get("found");
              check(found.size() == keys.size(), ctx + "：found 长度不符");
              @SuppressWarnings("unchecked")
              List<Object> values = (List<Object>) st.get("values");
              @SuppressWarnings("unchecked")
              List<Object> lens = (List<Object>) st.get("value_lens");
              for (int j = 0; j < keys.size(); j++) {
                boolean hit = Boolean.TRUE.equals(found.get(j));
                if (hit) {
                  check(got.get(j) != null, ctx + "：第 " + j + " 项应命中");
                  byte[] want;
                  if (values != null && !values.isEmpty()) {
                    want = bytes((String) values.get(j));
                  } else if (lens != null && !lens.isEmpty()) {
                    want = repeat((int) (long) (Long) lens.get(j));
                  } else {
                    want = new byte[0];
                  }
                  check(Arrays.equals(got.get(j), want), ctx + "：第 " + j + " 项值不符");
                } else {
                  check(got.get(j) == null, ctx + "：第 " + j + " 项应未命中");
                }
              }
            }
            break;

          case "scan":
            {
              int batch = (int) Math.max(1, numOr(st, "batch", 100L));
              byte[] lo = emptyToNull(strOr(st, "lo", ""));
              byte[] hi = emptyToNull(strOr(st, "hi", ""));
              List<String> gotKeys = new ArrayList<>();
              try (Ebony.Cursor c = db.cursor(lo, hi)) {
                while (true) {
                  List<Ebony.KV> part = c.nextBatch(batch);
                  if (part.isEmpty()) {
                    check(c.done(), ctx + "：空批之后必须是 done");
                    break;
                  }
                  check(part.size() <= batch, ctx + "：返回条数超过批大小");
                  for (Ebony.KV kv : part) {
                    gotKeys.add(new String(kv.key, StandardCharsets.UTF_8));
                  }
                }
              }
              @SuppressWarnings("unchecked")
              List<Object> want = (List<Object>) st.get("expect_keys");
              List<String> wantKeys = new ArrayList<>();
              for (Object w : want) {
                wantKeys.add((String) w);
              }
              check(gotKeys.equals(wantKeys), ctx + "：扫描结果不符 got=" + gotKeys + " want=" + wantKeys);
            }
            break;

          case "flush":
            db.flush();
            break;

          default:
            throw new AssertionError("未知 op: " + str(st, "op"));
        }
      }
    }
  }

  // ------------------------------------------------------------ 健壮性

  private static void robustness(Ebony eb) throws Exception {
    // 不可写路径必须报错而不是崩溃
    try {
      eb.open("/proc/definitely/not/writable/ebony");
      failures++;
      System.out.println("  FAIL 不可写路径应当报错");
    } catch (Ebony.Error e) {
      // 必须是真实错误码，不能是"没拿到错误码"的兜底 panic 码
      check(e.code != 0, "错误码不应为 0");
      check(
          e.code == Ebony.ERR_IO,
          "不可写路径应归类为 ERR_IO，实得 " + e.code + "（DD-084）");
      check(e.getMessage() != null && !e.getMessage().isEmpty(), "应有错误消息");
      System.out.println("  PASS 不可写路径报错（code=" + e.code + "）");
    }

    // 关闭后调用必须报错
    Path dir = Files.createTempDirectory("ebony-java-rb-");
    try {
      Ebony.DB db = eb.open(dir.toString());
      db.close();
      db.close(); // 幂等
      try {
        db.put(bytes("k"), bytes("v"));
        failures++;
        System.out.println("  FAIL 关闭后调用应当报错");
      } catch (Ebony.Error e) {
        System.out.println("  PASS 关闭后调用报错");
      }
    } finally {
      deleteRecursively(dir);
    }
  }

  // ------------------------------------------------------------ 工具

  private static void check(boolean ok, String what) {
    checks++;
    if (!ok) {
      failures++;
      throw new AssertionError(what);
    }
  }

  private static byte[] genValue(Map<String, Object> st) {
    Object lit = st.get("value");
    if (lit != null) {
      return bytes((String) lit);
    }
    Object n = st.get("value_len");
    if (n != null) {
      return repeat((int) (long) (Long) n);
    }
    return new byte[0];
  }

  private static byte[] repeat(int n) {
    byte[] b = new byte[Math.max(0, n)];
    Arrays.fill(b, (byte) 'v');
    return b;
  }

  private static byte[] bytes(String s) {
    return s == null ? new byte[0] : s.getBytes(StandardCharsets.UTF_8);
  }

  private static byte[] emptyToNull(String s) {
    return s.isEmpty() ? null : bytes(s);
  }

  private static String describe(byte[] b) {
    return b == null ? "null" : b.length + "B";
  }

  private static String str(Map<String, Object> m, String k) {
    Object v = m.get(k);
    if (v == null) {
      throw new AssertionError("缺字段 " + k);
    }
    return (String) v;
  }

  private static String strOr(Map<String, Object> m, String k, String def) {
    Object v = m.get(k);
    return v == null ? def : (String) v;
  }

  private static long num(Map<String, Object> m, String k) {
    Object v = m.get(k);
    if (v == null) {
      throw new AssertionError("缺字段 " + k);
    }
    return (Long) v;
  }

  private static long numOr(Map<String, Object> m, String k, long def) {
    Object v = m.get(k);
    return v == null ? def : (Long) v;
  }

  private static boolean bool(Map<String, Object> m, String k) {
    Object v = m.get(k);
    if (v == null) {
      throw new AssertionError("缺字段 " + k);
    }
    return Boolean.TRUE.equals(v);
  }

  private static void deleteRecursively(Path p) {
    try {
      if (!Files.exists(p)) {
        return;
      }
      Files.walk(p)
          .sorted((a, b) -> b.getNameCount() - a.getNameCount())
          .forEach(
              x -> {
                try {
                  Files.deleteIfExists(x);
                } catch (Exception ignored) {
                  // 尽力而为
                }
              });
    } catch (Exception ignored) {
      // 尽力而为
    }
  }
}
