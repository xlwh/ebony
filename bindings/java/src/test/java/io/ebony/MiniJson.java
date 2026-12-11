package io.ebony;

import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * 极小的 JSON 解析器（只为读 capi/conformance/scenarios.json）。
 *
 * <p>为什么不引第三方库：跨语言一致性测试的价值在于"所有绑定读**同一份文件**"。
 * 为了跑一个测试而引入 Jackson/Gson 会把依赖面做大，也让"从零开始跑通"变难。
 * 场景文件的 schema 很简单，一个递归下降解析器足够。
 *
 * <p>支持：object / array / string（含转义）/ number / true / false / null。
 */
final class MiniJson {

  private final String src;
  private int pos;

  private MiniJson(String src) {
    this.src = src;
    this.pos = 0;
  }

  static Object parse(String text) {
    MiniJson p = new MiniJson(text);
    p.skipWs();
    Object v = p.value();
    p.skipWs();
    if (p.pos != p.src.length()) {
      throw new IllegalArgumentException("JSON 尾部有多余内容，位置 " + p.pos);
    }
    return v;
  }

  private void skipWs() {
    while (pos < src.length()) {
      char c = src.charAt(pos);
      if (c == ' ' || c == '\t' || c == '\n' || c == '\r') {
        pos++;
      } else {
        break;
      }
    }
  }

  private char peek() {
    if (pos >= src.length()) {
      throw new IllegalArgumentException("JSON 意外结束");
    }
    return src.charAt(pos);
  }

  private void expect(char c) {
    if (peek() != c) {
      throw new IllegalArgumentException("期望 '" + c + "'，实得 '" + peek() + "'，位置 " + pos);
    }
    pos++;
  }

  private Object value() {
    skipWs();
    char c = peek();
    switch (c) {
      case '{':
        return object();
      case '[':
        return array();
      case '"':
        return string();
      case 't':
        literal("true");
        return Boolean.TRUE;
      case 'f':
        literal("false");
        return Boolean.FALSE;
      case 'n':
        literal("null");
        return null;
      default:
        return number();
    }
  }

  private void literal(String word) {
    if (!src.startsWith(word, pos)) {
      throw new IllegalArgumentException("期望 " + word + "，位置 " + pos);
    }
    pos += word.length();
  }

  private Map<String, Object> object() {
    expect('{');
    Map<String, Object> out = new LinkedHashMap<>();
    skipWs();
    if (peek() == '}') {
      pos++;
      return out;
    }
    while (true) {
      skipWs();
      String k = string();
      skipWs();
      expect(':');
      out.put(k, value());
      skipWs();
      char c = peek();
      if (c == ',') {
        pos++;
        continue;
      }
      expect('}');
      return out;
    }
  }

  private List<Object> array() {
    expect('[');
    List<Object> out = new ArrayList<>();
    skipWs();
    if (peek() == ']') {
      pos++;
      return out;
    }
    while (true) {
      out.add(value());
      skipWs();
      char c = peek();
      if (c == ',') {
        pos++;
        continue;
      }
      expect(']');
      return out;
    }
  }

  private String string() {
    expect('"');
    StringBuilder sb = new StringBuilder();
    while (true) {
      char c = peek();
      pos++;
      if (c == '"') {
        return sb.toString();
      }
      if (c != '\\') {
        sb.append(c);
        continue;
      }
      char e = peek();
      pos++;
      switch (e) {
        case '"':
          sb.append('"');
          break;
        case '\\':
          sb.append('\\');
          break;
        case '/':
          sb.append('/');
          break;
        case 'b':
          sb.append('\b');
          break;
        case 'f':
          sb.append('\f');
          break;
        case 'n':
          sb.append('\n');
          break;
        case 'r':
          sb.append('\r');
          break;
        case 't':
          sb.append('\t');
          break;
        case 'u':
          String hex = src.substring(pos, pos + 4);
          pos += 4;
          sb.append((char) Integer.parseInt(hex, 16));
          break;
        default:
          throw new IllegalArgumentException("未知转义 \\" + e);
      }
    }
  }

  private Number number() {
    int start = pos;
    if (pos < src.length() && (src.charAt(pos) == '-' || src.charAt(pos) == '+')) {
      pos++;
    }
    while (pos < src.length() && "0123456789.eE+-".indexOf(src.charAt(pos)) >= 0) {
      pos++;
    }
    String tok = src.substring(start, pos);
    if (tok.isEmpty()) {
      throw new IllegalArgumentException("非法数字，位置 " + start);
    }
    if (tok.contains(".") || tok.contains("e") || tok.contains("E")) {
      return Double.parseDouble(tok);
    }
    return Long.parseLong(tok);
  }
}
