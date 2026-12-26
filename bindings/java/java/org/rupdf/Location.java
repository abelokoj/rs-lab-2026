package org.rupdf;

import java.util.Objects;

/**
 * Document chapter and page coordinate ({@code chapter}, {@code page}).
 */
public class Location {
    public final int chapter;
    public final int page;

    public Location(int chapter, int page) {
        this.chapter = chapter;
        this.page = page;
    }

    public Location(Location location, int page) {
        this.chapter = location.chapter;
        this.page = page;
    }

    public int getChapter() {
        return chapter;
    }

    public int getPage() {
        return page;
    }

    @Override
    public boolean equals(Object o) {
        if (this == o) return true;
        if (!(o instanceof Location other)) return false;
        return chapter == other.chapter && page == other.page;
    }

    @Override
    public int hashCode() {
        return Objects.hash(chapter, page);
    }

    @Override
    public String toString() {
        return "(" + chapter + ", " + page + ")";
    }
}
