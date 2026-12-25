package org.rupdf.android;

import android.graphics.Bitmap;

import java.io.ByteArrayOutputStream;

import org.rupdf.Image;

/**
 * Android {@link Image} bridge constructing a native RuPDF {@link Image} from an
 * {@link android.graphics.Bitmap}.
 */
public class AndroidImage extends Image {
    public AndroidImage(Bitmap bitmap) {
        super(encodePng(bitmap));
    }

    private static byte[] encodePng(Bitmap bitmap) {
        if (bitmap == null) {
            throw new IllegalArgumentException("bitmap must not be null");
        }
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) {
            throw new IllegalStateException("Failed to encode Android Bitmap to PNG");
        }
        return out.toByteArray();
    }
}
