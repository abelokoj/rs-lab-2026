package org.rupdf;

/**
 * ICC color conversion parameters (rendering intent, black-point compensation, overprint).
 */
public final class ColorParams {
    public enum RenderingIntent {
        PERCEPTUAL(0),
        RELATIVE_COLORIMETRIC(1),
        SATURATION(2),
        ABSOLUTE_COLORIMETRIC(3);

        public final int code;

        RenderingIntent(int code) {
            this.code = code;
        }
    }

    public static final int BP = 32;
    public static final int OP = 64;
    public static final int OPM = 128;

    private ColorParams() {}

    public static int pack(RenderingIntent ri, boolean bp, boolean op, boolean opm) {
        int flags = ri != null ? ri.code : RenderingIntent.RELATIVE_COLORIMETRIC.code;
        if (bp) flags |= BP;
        if (op) flags |= OP;
        if (opm) flags |= OPM;
        return flags;
    }

    public static RenderingIntent RI(int flags) {
        return switch (flags & 3) {
            case 0 -> RenderingIntent.PERCEPTUAL;
            case 2 -> RenderingIntent.SATURATION;
            case 3 -> RenderingIntent.ABSOLUTE_COLORIMETRIC;
            default -> RenderingIntent.RELATIVE_COLORIMETRIC;
        };
    }

    public static boolean BP(int flags) {
        return (flags & BP) != 0;
    }

    public static boolean OP(int flags) {
        return (flags & OP) != 0;
    }

    public static boolean OPM(int flags) {
        return (flags & OPM) != 0;
    }
}
