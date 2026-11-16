/*
 * Copyright 2013-2025 Real Logic Limited.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

import org.agrona.DirectBuffer;
import org.agrona.concurrent.UnsafeBuffer;
import uk.co.real_logic.sbe.PrimitiveType;
import uk.co.real_logic.sbe.ir.Encoding;
import uk.co.real_logic.sbe.ir.Ir;
import uk.co.real_logic.sbe.ir.Signal;
import uk.co.real_logic.sbe.ir.Token;
import uk.co.real_logic.sbe.otf.OtfHeaderDecoder;
import uk.co.real_logic.sbe.otf.OtfMessageDecoder;
import uk.co.real_logic.sbe.otf.TokenListener;
import uk.co.real_logic.sbe.xml.IrGenerator;
import uk.co.real_logic.sbe.xml.ParserOptions;
import uk.co.real_logic.sbe.xml.XmlSchemaParser;

import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.IdentityHashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * Golden fixture generator for the Rust crates of {@code rust-otf/}: decodes the messages of
 * an input file with sbe-tool's {@link OtfMessageDecoder} and writes one canonical JSON row
 * per message (format described in {@code rust-otf/golden/README.md}).
 * <p>
 * Usage: {@code java -cp <sbe-all jar> GoldenGen.java <repository root> <input.txt> <output.json>}
 * <p>
 * Input file, one directive per line: {@code schema <path>} (a {@code sbe-tool/<file>} path
 * names a schema of {@code sbe-tool/src/test/resources}, any other path one of
 * {@code rust-otf/schemas}), {@code envelope single|u16le}, then {@code message <name> <hex>}
 * lines.
 */
public final class GoldenGen
{
    public static void main(final String[] args) throws Exception
    {
        if (args.length != 3)
        {
            System.err.println("usage: GoldenGen <repository root> <input.txt> <output.json>");
            System.exit(2);
        }
        final Path root = Paths.get(args[0]);
        String schema = null;
        String envelope = "single";
        final List<String[]> messages = new ArrayList<>();
        for (final String raw : Files.readAllLines(Paths.get(args[1]), StandardCharsets.UTF_8))
        {
            final String line = raw.trim();
            if (line.isEmpty() || line.startsWith("#"))
            {
                continue;
            }
            final String[] parts = line.split("\\s+");
            switch (parts[0])
            {
                case "schema":
                    schema = parts[1];
                    break;
                case "envelope":
                    envelope = parts[1];
                    break;
                case "message":
                    messages.add(new String[]{ parts[1], parts[2] });
                    break;
                default:
                    throw new IllegalArgumentException("unknown directive: " + line);
            }
        }
        if (null == schema)
        {
            throw new IllegalArgumentException("no schema directive");
        }

        final Path schemaPath = schema.startsWith("sbe-tool/") ?
            root.resolve("sbe-tool/src/test/resources").resolve(schema.substring("sbe-tool/".length())) :
            root.resolve("rust-otf/schemas").resolve(schema);
        final Ir ir;
        try (InputStream in = Files.newInputStream(schemaPath))
        {
            ir = new IrGenerator().generate(XmlSchemaParser.parse(in, ParserOptions.DEFAULT));
        }
        final OtfHeaderDecoder header = new OtfHeaderDecoder(ir.headerStructure());

        final List<Object> out = new ArrayList<>();
        for (final String[] m : messages)
        {
            final byte[] bytes = unhex(m[1]);
            final List<Object> rows = new ArrayList<>();
            if ("u16le".equals(envelope))
            {
                int at = 0;
                while (at < bytes.length)
                {
                    final int len = (bytes[at] & 0xFF) | ((bytes[at + 1] & 0xFF) << 8);
                    final byte[] msg = new byte[len];
                    System.arraycopy(bytes, at + 2, msg, 0, len);
                    rows.add(decode(ir, header, msg));
                    at += 2 + len;
                }
            }
            else
            {
                rows.add(decode(ir, header, bytes));
            }
            final Map<String, Object> entry = new LinkedHashMap<>();
            entry.put("name", m[0]);
            entry.put("hex", m[1]);
            entry.put("rows", rows);
            out.add(entry);
        }

        final Map<String, Object> fixture = new LinkedHashMap<>();
        fixture.put("generator", "sbe-tool OtfMessageDecoder (GoldenGen)");
        fixture.put("schema", schema);
        fixture.put("envelope", envelope);
        fixture.put("messages", out);
        final StringBuilder sb = new StringBuilder();
        writeJson(sb, fixture, "");
        sb.append('\n');
        Files.write(Paths.get(args[2]), sb.toString().getBytes(StandardCharsets.UTF_8));
    }

    private static Map<String, Object> decode(final Ir ir, final OtfHeaderDecoder header, final byte[] msg)
    {
        final DirectBuffer buffer = new UnsafeBuffer(msg);
        final int templateId = header.getTemplateId(buffer, 0);
        final int actingVersion = header.getSchemaVersion(buffer, 0);
        final int blockLength = header.getBlockLength(buffer, 0);
        final List<Token> tokens = ir.getMessage(templateId);
        final RowListener listener = new RowListener(tokens, actingVersion);
        listener.row.put("_sbe_template_id", (long)templateId);
        listener.row.put("_sbe_schema_version", (long)actingVersion);
        listener.row.put("_sbe_block_length", (long)blockLength);
        OtfMessageDecoder.decode(buffer, header.encodedLength(), actingVersion, blockLength, tokens, listener);
        return listener.row;
    }

    /**
     * Builds the canonical row of one message. Version gating, null values and names follow
     * the canonical format; the decoding itself is sbe-tool's.
     */
    static final class RowListener implements TokenListener
    {
        final Map<String, Object> row = new LinkedHashMap<>();
        private final int actingVersion;
        private final Map<Token, Boolean> emptyGroups = new IdentityHashMap<>();
        private final Deque<Map<String, Object>> objects = new ArrayDeque<>();
        private final Deque<Boolean> compositePresent = new ArrayDeque<>();
        private final Deque<List<Object>> groups = new ArrayDeque<>();

        RowListener(final List<Token> tokens, final int actingVersion)
        {
            this.actingVersion = actingVersion;
            for (int i = 0; i < tokens.size(); i++)
            {
                final Token t = tokens.get(i);
                if (t.signal() == Signal.BEGIN_GROUP)
                {
                    final Token dimension = tokens.get(i + 1);
                    final Token next = tokens.get(i + 1 + dimension.componentTokenCount());
                    emptyGroups.put(t, next.signal() == Signal.END_GROUP);
                }
            }
            objects.push(row);
        }

        private boolean present(final int version)
        {
            return version <= actingVersion && (compositePresent.isEmpty() || compositePresent.peek());
        }

        public void onBeginMessage(final Token token)
        {
        }

        public void onEndMessage(final Token token)
        {
        }

        public void onEncoding(
            final Token fieldToken,
            final DirectBuffer buffer,
            final int index,
            final Token typeToken,
            final int actingVersion)
        {
            final String name = compositePresent.isEmpty() ? fieldToken.name() : typeToken.name();
            final boolean isPresent = present(Math.max(fieldToken.version(), typeToken.version()));
            objects.peek().put(name, isPresent || typeToken.isConstantEncoding() && !compositePresent.isEmpty() ?
                encodingValue(fieldToken, buffer, index, typeToken) : null);
        }

        private Object encodingValue(
            final Token fieldToken, final DirectBuffer buffer, final int index, final Token typeToken)
        {
            final Encoding encoding = typeToken.encoding();
            final PrimitiveType type = encoding.primitiveType();
            final boolean optional = encoding.presence() == Encoding.Presence.OPTIONAL ||
                fieldToken.encoding().presence() == Encoding.Presence.OPTIONAL;
            if (typeToken.isConstantEncoding())
            {
                if (type == PrimitiveType.CHAR)
                {
                    return encoding.constValue().toString();
                }
                final boolean isFloat = type == PrimitiveType.FLOAT || type == PrimitiveType.DOUBLE;
                return isFloat ? scalar(type, 0, encoding.constValue().doubleValue()) :
                    scalar(type, encoding.constValue().longValue(), 0);
            }
            final int length = typeToken.arrayLength();
            if (type == PrimitiveType.CHAR)
            {
                final byte[] bytes = new byte[length];
                buffer.getBytes(index, bytes);
                int end = 0;
                while (end < length && bytes[end] != 0)
                {
                    end++;
                }
                final long nullChar = encoding.applicableNullValue().longValue();
                if (optional && (end == 0 || (length == 1 && (bytes[0] & 0xFF) == nullChar)))
                {
                    return null;
                }
                return new String(bytes, 0, end, StandardCharsets.UTF_8);
            }
            if (length == 1)
            {
                return item(buffer, index, encoding, optional);
            }
            final List<Object> items = new ArrayList<>();
            for (int i = 0; i < length; i++)
            {
                items.add(item(buffer, index + i * type.size(), encoding, optional));
            }
            return items;
        }

        private static Object item(
            final DirectBuffer buffer, final int index, final Encoding encoding, final boolean optional)
        {
            final PrimitiveType type = encoding.primitiveType();
            if (type == PrimitiveType.FLOAT || type == PrimitiveType.DOUBLE)
            {
                final double v = type == PrimitiveType.FLOAT ?
                    buffer.getFloat(index, encoding.byteOrder()) : buffer.getDouble(index, encoding.byteOrder());
                final double nullValue = encoding.applicableNullValue().doubleValue();
                if (optional && (Double.isNaN(nullValue) ? Double.isNaN(v) : v == nullValue))
                {
                    return null;
                }
                return scalar(type, 0, v);
            }
            final long raw = getLong(buffer, index, encoding);
            if (optional && raw == encoding.applicableNullValue().longValue())
            {
                return null;
            }
            return scalar(type, raw, 0);
        }

        private static long getLong(final DirectBuffer buffer, final int index, final Encoding encoding)
        {
            switch (encoding.primitiveType())
            {
                case CHAR:
                case UINT8:
                    return buffer.getByte(index) & 0xFF;
                case INT8:
                    return buffer.getByte(index);
                case INT16:
                    return buffer.getShort(index, encoding.byteOrder());
                case UINT16:
                    return buffer.getShort(index, encoding.byteOrder()) & 0xFFFF;
                case INT32:
                    return buffer.getInt(index, encoding.byteOrder());
                case UINT32:
                    return buffer.getInt(index, encoding.byteOrder()) & 0xFFFF_FFFFL;
                default:
                    return buffer.getLong(index, encoding.byteOrder());
            }
        }

        private static Object scalar(final PrimitiveType type, final long raw, final double v)
        {
            switch (type)
            {
                case FLOAT:
                case DOUBLE:
                    if (Double.isNaN(v))
                    {
                        return "NaN";
                    }
                    if (Double.isInfinite(v))
                    {
                        return v > 0 ? "Infinity" : "-Infinity";
                    }
                    return v;
                case UINT64:
                    return Long.toUnsignedString(raw);
                default:
                    return raw;
            }
        }

        public void onEnum(
            final Token fieldToken,
            final DirectBuffer buffer,
            final int index,
            final List<Token> tokens,
            final int fromIndex,
            final int toIndex,
            final int actingVersion)
        {
            final Token begin = tokens.get(fromIndex);
            final String name = compositePresent.isEmpty() ? fieldToken.name() : begin.name();
            if (!present(Math.max(fieldToken.version(), begin.version())))
            {
                objects.peek().put(name, null);
                return;
            }
            if (fieldToken.isConstantEncoding())
            {
                final String ref = fieldToken.encoding().constValue().toString();
                objects.peek().put(name, ref.substring(ref.indexOf('.') + 1));
                return;
            }
            final Encoding encoding = begin.encoding();
            final long raw = getLong(buffer, index, encoding);
            if (raw == encoding.applicableNullValue().longValue())
            {
                objects.peek().put(name, null);
                return;
            }
            String value = null;
            for (int i = fromIndex + 1; i < toIndex; i++)
            {
                final Token t = tokens.get(i);
                if (t.signal() == Signal.VALID_VALUE && t.encoding().constValue().longValue() == raw)
                {
                    value = t.name();
                }
            }
            if (null == value)
            {
                value = encoding.primitiveType() == PrimitiveType.UINT64 ?
                    Long.toUnsignedString(raw) : Long.toString(signed(encoding.primitiveType(), raw));
            }
            objects.peek().put(name, value);
        }

        private static long signed(final PrimitiveType type, final long raw)
        {
            // `char` is unsigned in the canonical format.
            return type == PrimitiveType.INT8 ? (byte)raw : raw;
        }

        public void onBitSet(
            final Token fieldToken,
            final DirectBuffer buffer,
            final int index,
            final List<Token> tokens,
            final int fromIndex,
            final int toIndex,
            final int actingVersion)
        {
            final Token begin = tokens.get(fromIndex);
            final String name = compositePresent.isEmpty() ? fieldToken.name() : begin.name();
            if (!present(Math.max(fieldToken.version(), begin.version())))
            {
                objects.peek().put(name, null);
                return;
            }
            final long raw = getLong(buffer, index, begin.encoding());
            final Map<String, Object> choices = new LinkedHashMap<>();
            for (int i = fromIndex + 1; i < toIndex; i++)
            {
                final Token t = tokens.get(i);
                if (t.signal() == Signal.CHOICE)
                {
                    final long bit = t.encoding().constValue().longValue();
                    choices.put(t.name(), t.version() <= this.actingVersion && ((raw >>> bit) & 1) == 1);
                }
            }
            objects.peek().put(name, choices);
        }

        public void onBeginComposite(
            final Token fieldToken, final List<Token> tokens, final int fromIndex, final int toIndex)
        {
            final Token begin = tokens.get(fromIndex);
            final boolean isPresent = present(Math.max(fieldToken.version(), begin.version()));
            final String name = compositePresent.isEmpty() ? fieldToken.name() : begin.name();
            final Map<String, Object> composite = new LinkedHashMap<>();
            objects.peek().put(name, isPresent ? composite : null);
            compositePresent.push(isPresent);
            objects.push(composite);
        }

        public void onEndComposite(
            final Token fieldToken, final List<Token> tokens, final int fromIndex, final int toIndex)
        {
            objects.pop();
            compositePresent.pop();
        }

        public void onGroupHeader(final Token token, final int numInGroup)
        {
            if (token.version() > actingVersion)
            {
                objects.peek().put(token.name(), null);
                return;
            }
            final List<Object> entries = new ArrayList<>();
            objects.peek().put(token.name(), entries);
            if (numInGroup > 0)
            {
                groups.push(entries);
            }
        }

        public void onBeginGroup(final Token token, final int groupIndex, final int numInGroup)
        {
            final Map<String, Object> entry = new LinkedHashMap<>();
            if (emptyGroups.getOrDefault(token, false))
            {
                entry.put("_sbe_entry", (long)groupIndex);
            }
            groups.peek().add(entry);
            objects.push(entry);
        }

        public void onEndGroup(final Token token, final int groupIndex, final int numInGroup)
        {
            objects.pop();
            if (groupIndex == numInGroup - 1)
            {
                groups.pop();
            }
        }

        public void onVarData(
            final Token fieldToken, final DirectBuffer buffer, final int index, final int length, final Token typeToken)
        {
            if (fieldToken.version() > actingVersion)
            {
                objects.peek().put(fieldToken.name(), null);
                return;
            }
            final byte[] bytes = new byte[length];
            buffer.getBytes(index, bytes);
            objects.peek().put(fieldToken.name(), null != typeToken.encoding().characterEncoding() ?
                new String(bytes, StandardCharsets.UTF_8) : hex(bytes));
        }
    }

    private static byte[] unhex(final String s)
    {
        final byte[] out = new byte[s.length() / 2];
        for (int i = 0; i < out.length; i++)
        {
            out[i] = (byte)Integer.parseInt(s.substring(2 * i, 2 * i + 2), 16);
        }
        return out;
    }

    private static String hex(final byte[] bytes)
    {
        final StringBuilder sb = new StringBuilder();
        for (final byte b : bytes)
        {
            sb.append(String.format("%02x", b & 0xFF));
        }
        return sb.toString();
    }

    @SuppressWarnings("unchecked")
    private static void writeJson(final StringBuilder sb, final Object v, final String indent)
    {
        if (null == v)
        {
            sb.append("null");
        }
        else if (v instanceof String)
        {
            sb.append('"');
            for (final char c : ((String)v).toCharArray())
            {
                if (c == '"' || c == '\\')
                {
                    sb.append('\\').append(c);
                }
                else if (c < 0x20)
                {
                    sb.append(String.format("\\u%04x", (int)c));
                }
                else
                {
                    sb.append(c);
                }
            }
            sb.append('"');
        }
        else if (v instanceof Map)
        {
            final Map<String, Object> m = (Map<String, Object>)v;
            sb.append('{');
            String sep = "";
            for (final Map.Entry<String, Object> e : m.entrySet())
            {
                sb.append(sep).append('\n').append(indent).append("  ");
                writeJson(sb, e.getKey(), "");
                sb.append(": ");
                writeJson(sb, e.getValue(), indent + "  ");
                sep = ",";
            }
            sb.append(m.isEmpty() ? "" : "\n" + indent).append('}');
        }
        else if (v instanceof List)
        {
            final List<Object> l = (List<Object>)v;
            sb.append('[');
            String sep = "";
            for (final Object o : l)
            {
                sb.append(sep);
                writeJson(sb, o, indent);
                sep = ", ";
            }
            sb.append(']');
        }
        else
        {
            sb.append(v);
        }
    }
}
