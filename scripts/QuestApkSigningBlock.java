import com.android.apksig.apk.ApkUtils;
import com.android.apksig.util.DataSources;
import java.io.IOException;
import java.io.RandomAccessFile;
import java.nio.ByteOrder;

/** Enforces Schorl's v2-only signing block policy before certificate verification. */
class QuestApkSigningBlock {
    private static final int V2_SIGNATURE = 0x7109871a;
    private static final int VERITY_PADDING = 0x42726577;

    public static void main(String[] args) throws Exception {
        try (var file = new RandomAccessFile(args[0], "r")) {
            var block = ApkUtils.findApkSigningBlock(DataSources.asDataSource(file)).getContents();
            long offset = Long.BYTES;
            long end = block.size() - Long.BYTES - 16; // Footer size and magic.
            boolean hasV2 = false;

            while (offset < end) {
                long remaining = end - offset;
                if (remaining < Long.BYTES + Integer.BYTES) {
                    throw new IOException("Truncated APK signing block entry");
                }
                var header = block.getByteBuffer(offset, Long.BYTES + Integer.BYTES)
                        .order(ByteOrder.LITTLE_ENDIAN);
                long size = header.getLong();
                int id = header.getInt();
                if (size < Integer.BYTES || size > remaining - Long.BYTES) {
                    throw new IOException("Invalid APK signing block entry size");
                }
                if (id == V2_SIGNATURE) {
                    if (hasV2) {
                        throw new IOException("Duplicate APK v2 signing block");
                    }
                    hasV2 = true;
                } else if (id != VERITY_PADDING) {
                    throw new IOException("Unexpected APK signing block entry: 0x%08x".formatted(id));
                }
                offset += Long.BYTES + size;
            }
            if (!hasV2) {
                throw new IOException("Missing APK v2 signing block");
            }
        }
    }
}
