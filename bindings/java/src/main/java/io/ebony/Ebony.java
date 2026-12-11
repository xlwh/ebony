package io.ebony;

import java.io.IOException;
import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemoryLayout;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;

/**
 * Ebony 嵌入式 KV 引擎的 Java 绑定（Panama FFM over C ABI）。
 *
 * <h2>为什么用 Panama 而不是 JNI</h2>
 *
 * Panama 直接调用 C ABI，<b>不需要写 C 胶水</b>，也不需要再维护一层 JNI 导出；
 * JNI 的每一层胶水都是额外的 UB 面。
 *
 * <h2>版本要求</h2>
 *
 * Panama 在 <b>Java 22 正式</b>（JEP 454）。Java 21 上是<b>预览特性</b>，运行时需要
 * {@code --enable-preview}。Java 8 及更早不支持（那类环境需要 JNI 路径）。
 *
 * <h2>Arena 生命周期（必读）</h2>
 *
 * Java 的 GC 管不到 C 侧内存。本绑定<b>每次调用都用独立的 {@code Arena.ofConfined()}</b>
 * 分配入参缓冲，调用返回后立即关闭，并把结果<b>拷贝</b>成 Java 数组/字符串。
 * 因此调用方不需要（也不能）手动释放任何 native 内存。
 *
 * <h2>批量优先</h2>
 *
 * FFI 调用开销典型 50–200ns/次（Panama 比 cgo 低）。点查命中 ~10µs 时无所谓，
 * 但<b>负查询只有 ~0.2µs</b>，逐条调用会占 20% 以上。因此主路径是：
 * {@code writeBatch} / {@code multiGet} / {@code Cursor.nextBatch}。
 */
public final class Ebony implements AutoCloseable {

  /** ABI 版本：与 capi/ebony.h 一致。 */
  public static final int ABI_VERSION = 1;

  // ---- 错误码（只增不改、永不复用） ----
  public static final int OK = 0;
  public static final int ERR_IO = 1;
  public static final int ERR_MANIFEST = 2;
  public static final int ERR_WAL = 3;
  public static final int ERR_SST = 4;
  public static final int ERR_VLOG = 5;
  public static final int ERR_COMPACTION = 6;
  public static final int ERR_CORRUPT = 7;
  public static final int ERR_INVALID_OPTIONS = 8;
  public static final int ERR_READ_ONLY = 9;
  public static final int ERR_STALLED = 10;
  public static final int ERR_INTERNAL_PANIC = 11;

  /** C ABI 错误码的 Java 表示。 */
  public static final class Error extends RuntimeException {
    private static final long serialVersionUID = 1L;
    /** 稳定整数码（按它做 switch，不要解析 message）。 */
    public final int code;

    Error(int code, String message) {
      super("ebony: code=" + code + " " + message);
      this.code = code;
    }

    /** 写入被水位拒绝时可以重试（目前只有这一种）。 */
    public boolean retryable() {
      return code == ERR_STALLED;
    }
  }

  /** 一次写操作。{@code delete=true} 时忽略 {@code value}。 */
  public static final class Op {
    final byte[] key;
    final byte[] value;
    final boolean delete;

    public Op(byte[] key, byte[] value) {
      this(key, value, false);
    }

    public Op(byte[] key, byte[] value, boolean delete) {
      this.key = key == null ? new byte[0] : key;
      this.value = value == null ? new byte[0] : value;
      this.delete = delete;
    }

    public static Op delete(byte[] key) {
      return new Op(key, null, true);
    }
  }

  /** 游标返回的一个键值对。 */
  public static final class KV {
    public final byte[] key;
    public final byte[] value;

    KV(byte[] key, byte[] value) {
      this.key = key;
      this.value = value;
    }
  }

  // ---- 结构体布局（与 capi/ebony.h 逐字段对应） ----

  private static final MemoryLayout ERR_LAYOUT =
      MemoryLayout.structLayout(
              ValueLayout.JAVA_INT.withName("code"),
              MemoryLayout.paddingLayout(4),
              ValueLayout.ADDRESS.withName("message"))
          .withName("ebony_error_t");

  private static final MemoryLayout SLICE_LAYOUT =
      MemoryLayout.structLayout(
              ValueLayout.ADDRESS.withName("ptr"), ValueLayout.JAVA_LONG.withName("len"))
          .withName("ebony_slice_t");

  private static final MemoryLayout KV_LAYOUT =
      MemoryLayout.structLayout(
              ValueLayout.ADDRESS.withName("key"),
              ValueLayout.JAVA_LONG.withName("key_len"),
              ValueLayout.ADDRESS.withName("value"),
              ValueLayout.JAVA_LONG.withName("value_len"))
          .withName("ebony_kv_t");

  private static final MemoryLayout OP_LAYOUT =
      MemoryLayout.structLayout(
              ValueLayout.ADDRESS.withName("key"),
              ValueLayout.JAVA_LONG.withName("key_len"),
              ValueLayout.ADDRESS.withName("value"),
              ValueLayout.JAVA_LONG.withName("value_len"),
              ValueLayout.JAVA_BYTE.withName("is_delete"),
              MemoryLayout.paddingLayout(7))
          .withName("ebony_op_t");

  // 字段偏移（用显式偏移而不是 VarHandle：VarHandle 的坐标签名在 Java 21 预览版
  // 上有推断问题，显式偏移更直白也更好排查）。
  private static final long ERR_CODE_OFF =
      ERR_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("code"));
  private static final long ERR_MSG_OFF =
      ERR_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("message"));
  private static final long SLICE_PTR_OFF =
      SLICE_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("ptr"));
  private static final long SLICE_LEN_OFF =
      SLICE_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("len"));
  private static final long KV_KEY_OFF =
      KV_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("key"));
  private static final long KV_KEY_LEN_OFF =
      KV_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("key_len"));
  private static final long KV_VALUE_OFF =
      KV_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("value"));
  private static final long KV_VALUE_LEN_OFF =
      KV_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("value_len"));
  private static final long OP_KEY_OFF =
      OP_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("key"));
  private static final long OP_KEY_LEN_OFF =
      OP_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("key_len"));
  private static final long OP_VALUE_OFF =
      OP_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("value"));
  private static final long OP_VALUE_LEN_OFF =
      OP_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("value_len"));
  private static final long OP_IS_DELETE_OFF =
      OP_LAYOUT.byteOffset(MemoryLayout.PathElement.groupElement("is_delete"));

  static {
    // 布局必须与 C 侧一致；不一致时宁可启动就炸，也不要跑出静默错误。
    checkLayout(ERR_LAYOUT.byteSize(), 16, "ebony_error_t");
    checkLayout(SLICE_LAYOUT.byteSize(), 16, "ebony_slice_t");
    checkLayout(KV_LAYOUT.byteSize(), 32, "ebony_kv_t");
    checkLayout(OP_LAYOUT.byteSize(), 40, "ebony_op_t");
  }

  private static void checkLayout(long got, long want, String name) {
    if (got != want) {
      throw new IllegalStateException(
          name + " 布局不符：Java=" + got + " 期望=" + want + "（是否为 32 位 JVM？）");
    }
  }

  // ---- 方法句柄 ----

  private final Arena libArena;
  private final MethodHandle hAbiVersion;
  private final MethodHandle hVersion;
  private final MethodHandle hDbOpen;
  private final MethodHandle hDbFree;
  private final MethodHandle hPut;
  private final MethodHandle hDelete;
  private final MethodHandle hWriteBatch;
  private final MethodHandle hGet;
  private final MethodHandle hMultiGet;
  private final MethodHandle hCursorNew;
  private final MethodHandle hCursorNextN;
  private final MethodHandle hCursorIsDone;
  private final MethodHandle hCursorFree;
  private final MethodHandle hFlush;
  private final MethodHandle hBytesFree;
  private final MethodHandle hKvArrayFree;
  private final MethodHandle hErrorFree;

  private Ebony(SymbolLookup lookup, Linker linker, Arena libArena) {
    this.libArena = libArena;
    ValueLayout P = ValueLayout.ADDRESS;
    ValueLayout J = ValueLayout.JAVA_LONG;
    ValueLayout I = ValueLayout.JAVA_INT;

    hAbiVersion = down(linker, lookup, "ebony_abi_version", FunctionDescriptor.of(I));
    hVersion = down(linker, lookup, "ebony_version", FunctionDescriptor.of(P));
    hDbOpen =
        down(
            linker,
            lookup,
            "ebony_db_open",
            FunctionDescriptor.of(P, P, J, I, J, P));
    hDbFree = down(linker, lookup, "ebony_db_free", FunctionDescriptor.ofVoid(P, P));
    hPut =
        down(
            linker,
            lookup,
            "ebony_put",
            FunctionDescriptor.of(I, P, P, J, P, J, P));
    hDelete = down(linker, lookup, "ebony_delete", FunctionDescriptor.of(I, P, P, J, P));
    hWriteBatch =
        down(linker, lookup, "ebony_write_batch", FunctionDescriptor.of(I, P, P, J, P));
    hGet =
        down(
            linker,
            lookup,
            "ebony_get",
            FunctionDescriptor.of(I, P, P, J, P, P, P, P));
    hMultiGet =
        down(linker, lookup, "ebony_multi_get", FunctionDescriptor.of(I, P, P, J, P, P));
    hCursorNew =
        down(
            linker,
            lookup,
            "ebony_cursor_new",
            FunctionDescriptor.of(P, P, P, J, P, J, P));
    hCursorNextN =
        down(linker, lookup, "ebony_cursor_next_n", FunctionDescriptor.of(I, P, J, P, P, P));
    hCursorIsDone = down(linker, lookup, "ebony_cursor_is_done", FunctionDescriptor.of(I, P));
    hCursorFree = down(linker, lookup, "ebony_cursor_free", FunctionDescriptor.ofVoid(P));
    hFlush = down(linker, lookup, "ebony_flush", FunctionDescriptor.of(I, P, P));
    hBytesFree = down(linker, lookup, "ebony_bytes_free", FunctionDescriptor.ofVoid(P, J));
    hKvArrayFree = down(linker, lookup, "ebony_kv_array_free", FunctionDescriptor.ofVoid(P, J));
    hErrorFree = down(linker, lookup, "ebony_error_free", FunctionDescriptor.ofVoid(P));
  }

  private static MethodHandle down(
      Linker linker, SymbolLookup lookup, String name, FunctionDescriptor fd) {
    MemorySegment sym =
        lookup
            .find(name)
            .orElseThrow(() -> new IllegalStateException("库里找不到符号 " + name));
    return linker.downcallHandle(sym, fd);
  }

  /**
   * 加载动态库。
   *
   * @param libPath libebony.so / libebony.dylib 的路径
   */
  public static Ebony load(Path libPath) {
    if (!Files.exists(libPath)) {
      throw new IllegalArgumentException("找不到动态库：" + libPath);
    }
    // 库的查找表必须活得比所有调用久 ⇒ 用进程级自动 Arena。
    Arena arena = Arena.ofAuto();
    Linker linker = Linker.nativeLinker();
    SymbolLookup lookup = SymbolLookup.libraryLookup(libPath.toAbsolutePath(), arena);
    Ebony e = new Ebony(lookup, linker, arena);
    int got = e.abiVersion();
    if (got != ABI_VERSION) {
      throw new Error(ERR_INVALID_OPTIONS, "ABI 版本不匹配：库=" + got + " 绑定=" + ABI_VERSION);
    }
    return e;
  }

  /** 按约定路径自动查找动态库（target/release 或 EBONY_LIB 环境变量）。 */
  public static Ebony load() {
    String env = System.getenv("EBONY_LIB");
    List<Path> candidates = new ArrayList<>();
    if (env != null && !env.isEmpty()) {
      candidates.add(Paths.get(env));
    }
    String[] names =
        System.getProperty("os.name").toLowerCase().contains("mac")
            ? new String[] {"libebony.dylib", "libebony.so"}
            : new String[] {"libebony.so", "libebony.dylib"};
    for (String profile : new String[] {"release", "debug"}) {
      for (String n : names) {
        candidates.add(Paths.get("target", profile, n).toAbsolutePath());
      }
    }
    for (Path p : candidates) {
      if (Files.exists(p)) {
        return load(p);
      }
    }
    throw new IllegalStateException(
        "找不到 Ebony 动态库。请先运行 ./scripts/build-capi.sh，"
            + "或用环境变量 EBONY_LIB 指定路径。已尝试：" + candidates);
  }

  public int abiVersion() {
    try {
      return (int) hAbiVersion.invokeExact();
    } catch (Throwable t) {
      throw rethrow(t);
    }
  }

  public String engineVersion() {
    try {
      MemorySegment p = (MemorySegment) hVersion.invokeExact();
      return readCString(p);
    } catch (Throwable t) {
      throw rethrow(t);
    }
  }

  // ---- 打开 ----

  public DB open(String path) {
    return open(path, false, 0);
  }

  public DB open(String path, boolean syncWrites, long writeBufferBytes) {
    byte[] raw = path.getBytes(java.nio.charset.StandardCharsets.UTF_8);
    try (Arena a = Arena.ofConfined()) {
      MemorySegment dir = a.allocate(Math.max(1, raw.length));
      MemorySegment.copy(raw, 0, dir, ValueLayout.JAVA_BYTE, 0, raw.length);
      MemorySegment err = a.allocate(ERR_LAYOUT);
      MemorySegment h =
          (MemorySegment)
              hDbOpen.invokeExact(
                  dir, (long) raw.length, syncWrites ? 1 : 0, writeBufferBytes, err);
      // 先让 C 侧的错误码正常抛出（这才是真实原因：路径不可写 = ERR_IO 等）。
      // 只有"句柄为空但错误码也为 0"这种不该发生的情况才用兜底码。
      throwIfError(err, false);
      if (h.equals(MemorySegment.NULL)) {
        throw new Error(ERR_INTERNAL_PANIC, "打开失败但没有错误码（C 侧未写 err）");
      }
      return new DB(this, h.address());
    } catch (Throwable t) {
      throw rethrow(t);
    }
  }

  @Override
  public void close() {
    // libArena 是 ofAuto()，由 GC 回收；这里无需显式关闭。
  }

  private static RuntimeException rethrow(Throwable t) {
    if (t instanceof RuntimeException) {
      return (RuntimeException) t;
    }
    if (t instanceof Error) {
      return (Error) t;
    }
    return new RuntimeException(t);
  }

  private void throwIfError(MemorySegment err, boolean ignoreCode) throws Throwable {
    int code = err.get(ValueLayout.JAVA_INT, ERR_CODE_OFF);
    if (code == OK) {
      return;
    }
    MemorySegment msgPtr = err.get(ValueLayout.ADDRESS, ERR_MSG_OFF);
    String msg = readCString(msgPtr);
    hErrorFree.invokeExact(err);
    if (!ignoreCode) {
      throw new Error(code, msg);
    }
  }

  // ---- 数据库 ----

  /** 一个打开的数据库。可被多个线程使用（内部读并发 + 单写者串行）。 */
  public static final class DB implements AutoCloseable {
    private final Ebony lib;
    private long handle;

    DB(Ebony lib, long handle) {
      this.lib = lib;
      this.handle = handle;
    }

    private MemorySegment h() {
      if (handle == 0) {
        throw new Error(ERR_INVALID_OPTIONS, "数据库已关闭");
      }
      return MemorySegment.ofAddress(handle);
    }

    @Override
    public void close() {
      if (handle != 0) {
        try (Arena a = Arena.ofConfined()) {
          MemorySegment err = a.allocate(ERR_LAYOUT);
          lib.hDbFree.invokeExact(h(), err);
          handle = 0;
        } catch (Throwable t) {
          throw rethrow(t);
        }
      }
    }

    // ---- 写 ----

    /** 写入单个键值（便利接口；批量请用 {@link #writeBatch}）。 */
    public void put(byte[] key, byte[] value) {
      byte[] k = key == null ? new byte[0] : key;
      byte[] v = value == null ? new byte[0] : value;
      try (Arena a = Arena.ofConfined()) {
        MemorySegment kp = copyIn(a, k);
        MemorySegment vp = copyIn(a, v);
        MemorySegment err = a.allocate(ERR_LAYOUT);
        int rc =
            (int) lib.hPut.invokeExact(h(), kp, (long) k.length, vp, (long) v.length, err);
        lib.throwIfError(err, false);
        checkRc(rc);
      } catch (Throwable t) {
        throw rethrow(t);
      }
    }

    /** 删除单个键。 */
    public void delete(byte[] key) {
      byte[] k = key == null ? new byte[0] : key;
      try (Arena a = Arena.ofConfined()) {
        MemorySegment kp = copyIn(a, k);
        MemorySegment err = a.allocate(ERR_LAYOUT);
        int rc = (int) lib.hDelete.invokeExact(h(), kp, (long) k.length, err);
        lib.throwIfError(err, false);
        checkRc(rc);
      } catch (Throwable t) {
        throw rethrow(t);
      }
    }

    /**
     * <b>批量写入（推荐）</b>：一次 FFI 调用完成多条写。
     *
     * <p>整个批次在引擎侧是一次 WAL 追加，但<b>不保证原子可见性</b>（读者可能看到
     * 批次的一部分）—— 与设计文档 12 篇 §2.1 的口径一致。
     */
    public void writeBatch(List<Op> ops) {
      if (ops.isEmpty()) {
        return;
      }
      int n = ops.size();
      try (Arena a = Arena.ofConfined()) {
        MemorySegment arr = a.allocate(OP_LAYOUT.byteSize() * n);
        for (int i = 0; i < n; i++) {
          Op op = ops.get(i);
          long base = OP_LAYOUT.byteSize() * i;
          arr.set(ValueLayout.ADDRESS, base + OP_KEY_OFF, copyIn(a, op.key));
          arr.set(ValueLayout.JAVA_LONG, base + OP_KEY_LEN_OFF, (long) op.key.length);
          if (op.delete) {
            arr.set(ValueLayout.JAVA_BYTE, base + OP_IS_DELETE_OFF, (byte) 1);
            arr.set(ValueLayout.ADDRESS, base + OP_VALUE_OFF, MemorySegment.NULL);
            arr.set(ValueLayout.JAVA_LONG, base + OP_VALUE_LEN_OFF, 0L);
          } else {
            arr.set(ValueLayout.ADDRESS, base + OP_VALUE_OFF, copyIn(a, op.value));
            arr.set(ValueLayout.JAVA_LONG, base + OP_VALUE_LEN_OFF, (long) op.value.length);
            arr.set(ValueLayout.JAVA_BYTE, base + OP_IS_DELETE_OFF, (byte) 0);
          }
        }
        MemorySegment err = a.allocate(ERR_LAYOUT);
        int rc = (int) lib.hWriteBatch.invokeExact(h(), arr, (long) n, err);
        lib.throwIfError(err, false);
        checkRc(rc);
      } catch (Throwable t) {
        throw rethrow(t);
      }
    }

    // ---- 读 ----

    /** 读取单个键。不存在返回 {@code null}。 */
    public byte[] get(byte[] key) {
      byte[] k = key == null ? new byte[0] : key;
      try (Arena a = Arena.ofConfined()) {
        MemorySegment kp = copyIn(a, k);
        MemorySegment outVal = a.allocate(ValueLayout.ADDRESS);
        MemorySegment outLen = a.allocate(ValueLayout.JAVA_LONG);
        MemorySegment outFound = a.allocate(ValueLayout.JAVA_INT);
        MemorySegment err = a.allocate(ERR_LAYOUT);
        int rc =
            (int)
                lib.hGet.invokeExact(
                    h(), kp, (long) k.length, outVal, outLen, outFound, err);
        lib.throwIfError(err, false);
        checkRc(rc);
        if (outFound.get(ValueLayout.JAVA_INT, 0) == 0) {
          return null;
        }
        MemorySegment vp = outVal.get(ValueLayout.ADDRESS, 0);
        long vlen = outLen.get(ValueLayout.JAVA_LONG, 0);
        byte[] out = vp.reinterpret(vlen).toArray(ValueLayout.JAVA_BYTE);
        lib.hBytesFree.invokeExact(vp, vlen);
        return out;
      } catch (Throwable t) {
        throw rethrow(t);
      }
    }

    /** <b>批量读取（推荐）</b>：返回与 keys 一一对应的列表，未命中为 {@code null}。 */
    public List<byte[]> multiGet(List<byte[]> keys) {
      List<byte[]> out = new ArrayList<>(keys.size());
      if (keys.isEmpty()) {
        return out;
      }
      int n = keys.size();
      try (Arena a = Arena.ofConfined()) {
        MemorySegment slices = a.allocate(SLICE_LAYOUT.byteSize() * n);
        for (int i = 0; i < n; i++) {
          byte[] k = keys.get(i);
          long base = SLICE_LAYOUT.byteSize() * i;
          slices.set(ValueLayout.ADDRESS, base + SLICE_PTR_OFF, copyIn(a, k));
          slices.set(ValueLayout.JAVA_LONG, base + SLICE_LEN_OFF, (long) k.length);
        }
        MemorySegment kvs = a.allocate(KV_LAYOUT.byteSize() * n);
        MemorySegment err = a.allocate(ERR_LAYOUT);
        int rc = (int) lib.hMultiGet.invokeExact(h(), slices, (long) n, kvs, err);
        if (rc != OK) {
          // 出错时可能有部分 value 已分配，逐个归还避免泄漏。
          for (int i = 0; i < n; i++) {
            long base = KV_LAYOUT.byteSize() * i;
            MemorySegment vp = kvs.get(ValueLayout.ADDRESS, base + KV_VALUE_OFF);
            long vlen = kvs.get(ValueLayout.JAVA_LONG, base + KV_VALUE_LEN_OFF);
            if (!vp.equals(MemorySegment.NULL)) {
              lib.hBytesFree.invokeExact(vp, vlen);
            }
          }
          lib.throwIfError(err, false);
        }
        lib.throwIfError(err, false);
        for (int i = 0; i < n; i++) {
          long base = KV_LAYOUT.byteSize() * i;
          MemorySegment vp = kvs.get(ValueLayout.ADDRESS, base + KV_VALUE_OFF);
          long vlen = kvs.get(ValueLayout.JAVA_LONG, base + KV_VALUE_LEN_OFF);
          if (vp.equals(MemorySegment.NULL)) {
            out.add(null);
          } else {
            out.add(vp.reinterpret(vlen).toArray(ValueLayout.JAVA_BYTE));
            lib.hBytesFree.invokeExact(vp, vlen);
          }
        }
        return out;
      } catch (Throwable t) {
        throw rethrow(t);
      }
    }

    // ---- 游标 ----

    /** 创建 {@code [lo, hi)} 的流式游标。{@code null} 表示该端不设界。 */
    public Cursor cursor(byte[] lo, byte[] hi) {
      byte[] l = lo == null ? new byte[0] : lo;
      byte[] u = hi == null ? new byte[0] : hi;
      try (Arena a = Arena.ofConfined()) {
        MemorySegment lp = copyIn(a, l);
        MemorySegment hp = copyIn(a, u);
        MemorySegment err = a.allocate(ERR_LAYOUT);
        MemorySegment ch =
            (MemorySegment)
                lib.hCursorNew.invokeExact(
                    h(), lp, (long) l.length, hp, (long) u.length, err);
        lib.throwIfError(err, false);
        if (ch.equals(MemorySegment.NULL)) {
          throw new Error(ERR_INTERNAL_PANIC, "创建游标失败但没有错误码（C 侧未写 err）");
        }
        return new Cursor(lib, ch.address());
      } catch (Throwable t) {
        throw rethrow(t);
      }
    }

    /** 全库流式迭代（内部用游标分批）。 */
    public List<KV> scanAll(int batch) {
      List<KV> out = new ArrayList<>();
      try (Cursor c = cursor(null, null)) {
        while (true) {
          List<KV> part = c.nextBatch(batch);
          if (part.isEmpty()) {
            return out;
          }
          out.addAll(part);
        }
      }
    }

    // ---- 维护 ----

    /** 把当前 memtable 落成 L0 SST。 */
    public void flush() {
      try (Arena a = Arena.ofConfined()) {
        MemorySegment err = a.allocate(ERR_LAYOUT);
        int rc = (int) lib.hFlush.invokeExact(h(), err);
        lib.throwIfError(err, false);
        checkRc(rc);
      } catch (Throwable t) {
        throw rethrow(t);
      }
    }
  }

  /** 流式扫描游标。<b>非线程安全</b>，且必须在所属 DB 关闭之前 close。 */
  public static final class Cursor implements AutoCloseable {
    private final Ebony lib;
    private long handle;

    Cursor(Ebony lib, long handle) {
      this.lib = lib;
      this.handle = handle;
    }

    /** 取下一批（最多 {@code n} 条）。返回空列表表示已扫完。 */
    public List<KV> nextBatch(int n) {
      List<KV> out = new ArrayList<>();
      if (handle == 0) {
        return out;
      }
      int want = Math.max(1, n);
      try (Arena a = Arena.ofConfined()) {
        MemorySegment outKvs = a.allocate(ValueLayout.ADDRESS);
        MemorySegment outN = a.allocate(ValueLayout.JAVA_LONG);
        MemorySegment err = a.allocate(ERR_LAYOUT);
        int rc =
            (int)
                lib.hCursorNextN.invokeExact(
                    MemorySegment.ofAddress(handle), (long) want, outKvs, outN, err);
        lib.throwIfError(err, false);
        checkRc(rc);
        long cnt = outN.get(ValueLayout.JAVA_LONG, 0);
        if (cnt == 0) {
          return out;
        }
        // C 侧返回的是裸地址（segment 长度为 0），必须按实际元素数 reinterpret
        // 之后才能按偏移读；否则会抛 IndexOutOfBoundsException。
        MemorySegment kvs =
            outKvs.get(ValueLayout.ADDRESS, 0).reinterpret(cnt * KV_LAYOUT.byteSize());
        for (int i = 0; i < cnt; i++) {
          long base = KV_LAYOUT.byteSize() * i;
          MemorySegment kp = kvs.get(ValueLayout.ADDRESS, base + KV_KEY_OFF);
          long klen = kvs.get(ValueLayout.JAVA_LONG, base + KV_KEY_LEN_OFF);
          MemorySegment vp = kvs.get(ValueLayout.ADDRESS, base + KV_VALUE_OFF);
          long vlen = kvs.get(ValueLayout.JAVA_LONG, base + KV_VALUE_LEN_OFF);
          out.add(
              new KV(
                  kp.reinterpret(klen).toArray(ValueLayout.JAVA_BYTE),
                  vp.reinterpret(vlen).toArray(ValueLayout.JAVA_BYTE)));
        }
        lib.hKvArrayFree.invokeExact(kvs, cnt);
        return out;
      } catch (Throwable t) {
        throw rethrow(t);
      }
    }

    /** 是否已扫完（不消耗数据）。 */
    public boolean done() {
      if (handle == 0) {
        return true;
      }
      try {
        return (int) lib.hCursorIsDone.invokeExact(MemorySegment.ofAddress(handle)) != 0;
      } catch (Throwable t) {
        throw rethrow(t);
      }
    }

    @Override
    public void close() {
      if (handle != 0) {
        try {
          lib.hCursorFree.invokeExact(MemorySegment.ofAddress(handle));
          handle = 0;
        } catch (Throwable t) {
          throw rethrow(t);
        }
      }
    }
  }

  // ---- 工具 ----

  /**
   * 读 NUL 结尾的 C 字符串。
   *
   * <p>为什么不用 {@code MemorySegment.getString}：它是 <b>Java 22</b> 才加入的 API
   * （Panama 在 22 才正式），Java 21 的预览版里没有。
   *
   * <p>安全性：逐字节读到 NUL 为止，而 C 侧返回的一定是 {@code CString}
   * （NUL 在分配块内），因此<b>实际访问永不越过真实分配</b>；
   * {@code reinterpret} 只是放宽"声称的长度"，本身不产生访问。
   */
  private static String readCString(MemorySegment seg) {
    if (seg == null || seg.equals(MemorySegment.NULL)) {
      return "";
    }
    final int cap = 8192; // 安全上限：本库的错误消息远短于此
    MemorySegment bounded = seg.reinterpret(cap);
    byte[] buf = new byte[cap];
    int n = 0;
    for (; n < cap; n++) {
      byte b = bounded.get(ValueLayout.JAVA_BYTE, n);
      if (b == 0) {
        break;
      }
      buf[n] = b;
    }
    return new String(buf, 0, n, java.nio.charset.StandardCharsets.UTF_8);
  }

  private static MemorySegment copyIn(Arena a, byte[] bytes) {
    if (bytes.length == 0) {
      return MemorySegment.NULL;
    }
    MemorySegment seg = a.allocate(bytes.length);
    MemorySegment.copy(bytes, 0, seg, ValueLayout.JAVA_BYTE, 0, bytes.length);
    return seg;
  }

  private static void checkRc(int rc) {
    if (rc != OK) {
      throw new Error(rc, "（错误详情已在上一步抛出；若看到本行说明 C 侧未写 message）");
    }
  }

  /** 便于示例/测试：按 OS 猜默认库文件名。 */
  public static Path defaultLibraryPath() throws IOException {
    String os = System.getProperty("os.name").toLowerCase();
    String name = os.contains("mac") ? "libebony.dylib" : "libebony.so";
    return Paths.get("target", "release", name).toAbsolutePath();
  }
}
