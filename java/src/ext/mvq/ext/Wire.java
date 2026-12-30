package mvq.ext;

import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;

/**
 * Framed wire protocol: u32 BE item count, then count x (u32 BE byte length, UTF-8 bytes).
 */
final class Wire {
    private static final int MAX_ITEMS = 1 << 20;
    private static final int MAX_ITEM_BYTES = 1 << 28; // 256 MiB

    private Wire() {}

    static void send(OutputStream out, List<String> items) throws IOException {
        ByteArrayOutputStream buf = new ByteArrayOutputStream(256);
        DataOutputStream dos = new DataOutputStream(buf);
        dos.writeInt(items.size());
        for (String item : items) {
            byte[] bytes = (item == null ? "" : item).getBytes(StandardCharsets.UTF_8);
            dos.writeInt(bytes.length);
            dos.write(bytes);
        }
        dos.flush();
        buf.writeTo(out);
        out.flush();
    }

    /**
     * Reads one framed message, or returns {@code null} on clean EOF before the count header.
     */
    static List<String> recv(InputStream in) throws IOException {
        int b0 = in.read();
        if (b0 == -1) {
            return null;
        }
        int b1 = readByteOrEof(in);
        int b2 = readByteOrEof(in);
        int b3 = readByteOrEof(in);
        int count = (b0 << 24) | (b1 << 16) | (b2 << 8) | b3;
        if (count < 0 || count > MAX_ITEMS) {
            throw new IOException("Invalid wire item count: " + count);
        }
        DataInputStream dis = new DataInputStream(in);
        List<String> out = new ArrayList<String>(count);
        for (int i = 0; i < count; i++) {
            int len = dis.readInt();
            if (len < 0 || len > MAX_ITEM_BYTES) {
                throw new IOException("Invalid wire item length: " + len);
            }
            byte[] bytes = new byte[len];
            dis.readFully(bytes);
            out.add(new String(bytes, StandardCharsets.UTF_8));
        }
        return out;
    }

    private static int readByteOrEof(InputStream in) throws IOException {
        int b = in.read();
        if (b == -1) {
            throw new EOFException("Truncated wire message header");
        }
        return b;
    }
}
