package android.hardware.display;

/** JVM-only double for the reflected SDK service. Never included in the DEX. */
public final class DisplayManagerGlobal {
    public static final class Info {
        public int displayId=33,ownerUid=2000,flags=4;
        public int logicalWidth=540,logicalHeight=960,rotation;
        public String name="DroidPaneLab-dl-0123456789abcdef0123456789abcdef-codec";
        public String uniqueId="virtual:test,33";
    }
    private static final DisplayManagerGlobal INSTANCE=new DisplayManagerGlobal();
    public static DisplayManagerGlobal getInstance(){return INSTANCE;}
    public Info info=new Info();
    public int[] getDisplayIds(boolean disabled){return new int[]{33,100,104};}
    public Info getDisplayInfo(int id){
        if(id==104)return null;
        if(id==100){
            Info mirror=new Info();
            mirror.displayId=id;
            mirror.name="DroidLink";
            return mirror;
        }
        return info;
    }
}
