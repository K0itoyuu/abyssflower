package fixture;

public final class LockedParser {
    public static int count;

    private static int read(Object lock, String s) {
        if (!Thread.holdsLock(lock)) throw new AssertionError();
        count++;
        return Integer.parseInt(s);
    }

    public static int parse(Object lock, String s, int fallback) {
        try {
            synchronized (lock) {
                int x = read(lock, s);
                if (x == 0) return 42;
                if (x < 0) return -1;
                count += x;
            }
            if (Thread.holdsLock(lock)) throw new AssertionError();
            return count;
        } catch (NumberFormatException ex) {
            if (Thread.holdsLock(lock)) throw new AssertionError();
            switch (fallback) {
                case 1: return -7;
                case 3: return -8;
                default: return -9;
            }
        }
    }
}
