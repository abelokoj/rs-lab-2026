package org.rupdf;

import java.io.File;
import java.io.IOException;
import java.io.RandomAccessFile;

/**
 * {@link SeekableInputOutputStream} implementation backed by a {@link RandomAccessFile}.
 */
public class FileStream implements SeekableInputOutputStream {
    protected final RandomAccessFile file;

    public FileStream(String path, String mode) throws IOException {
        this.file = new RandomAccessFile(path, mode);
    }

    public FileStream(File path, String mode) throws IOException {
        this.file = new RandomAccessFile(path, mode);
    }

    @Override
    public int read(byte[] b) throws IOException {
        return file.read(b);
    }

    @Override
    public void write(byte[] b, int off, int len) throws IOException {
        file.write(b, off, len);
    }

    @Override
    public long seek(long offset, int whence) throws IOException {
        long target = switch (whence) {
            case SEEK_SET -> offset;
            case SEEK_CUR -> file.getFilePointer() + offset;
            case SEEK_END -> file.length() + offset;
            default -> throw new IllegalArgumentException("Invalid seek whence: " + whence);
        };
        file.seek(Math.max(0L, target));
        return file.getFilePointer();
    }

    @Override
    public long position() throws IOException {
        return file.getFilePointer();
    }

    @Override
    public void truncate() throws IOException {
        file.setLength(file.getFilePointer());
    }

    @Override
    public void close() throws IOException {
        file.close();
    }
}
