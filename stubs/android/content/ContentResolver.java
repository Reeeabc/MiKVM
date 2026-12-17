package android.content;

public abstract class ContentResolver {
    public ContentResolver(Context context) {}

    protected IContentProvider acquireProvider(Context c, String name) { return null; }
    public boolean releaseProvider(IContentProvider icp) { return false; }
    protected IContentProvider acquireUnstableProvider(Context c, String name) { return null; }
    public boolean releaseUnstableProvider(IContentProvider icp) { return false; }
    public void unstableProviderDied(IContentProvider icp) {}
}
