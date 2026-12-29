// SPDX-License-Identifier: MIT OR Apache-2.0
package link;

import static link.Wire.*;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.File;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.Arrays;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.regex.Pattern;

/** Optional OEM command dialect, enabled only when help explicitly lists both verbs. */
final class CommandClipboard implements ClipboardSync.Port {
    interface Invoke {String run(String... args) throws Exception;}
    private final Invoke command;
    private final String get,set;
    private byte[] previous;
    private long revision;

    private static String invoke(String... args) throws Exception {
        String[] argv=new String[args.length+2];
        argv[0]="/system/bin/cmd";argv[1]="clipboard";
        System.arraycopy(args,0,argv,2,args.length);
        // Both the verb and text are argv entries. Do not run a command interpreter.
        Process child=new ProcessBuilder(argv).redirectError(new File("/dev/null")).start();
        FutureTask<String> task=new FutureTask<>(()->{
            try(InputStream in=child.getInputStream();ByteArrayOutputStream out=new ByteArrayOutputStream()){
                byte[] b=new byte[4096];
                int n;
                while((n=in.read(b))!=-1){
                    check(out.size()+n<=CHUNK+2,"oversize command output");
                    out.write(b,0,n);
                }
                return StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(out.toByteArray())).toString();
            }
        });
        Thread drain=new Thread(task,"clipboard-command");
        drain.setDaemon(true);
        try {
            child.getOutputStream().close();
            drain.start();
            check(child.waitFor(1500,TimeUnit.MILLISECONDS) && child.exitValue()==0,
                "clipboard command unavailable");
            return task.get(250,TimeUnit.MILLISECONDS);
        }finally{
            if(child.isAlive())child.destroyForcibly();
            task.cancel(true);
        }
    }

    static CommandClipboard open() throws Exception {return new CommandClipboard(CommandClipboard::invoke);}
    CommandClipboard(Invoke command) throws Exception {
        this.command=command;
        String help=command.run("help");
        String suffix=verb(help,"get-text") && verb(help,"set-text")?"-text":"";
        get="get"+suffix;
        set="set"+suffix;
        check(verb(help,get) && verb(help,set),"no supported clipboard command");
    }
    private static boolean verb(String help,String name){
        return Pattern.compile("(?m)^[ \\t]*(?:cmd clipboard )?"+Pattern.quote(name)+"(?:[ \\t]|$)").matcher(help).find();
    }
    @Override public long stamp() throws Exception {
        String s=read();
        byte[] id=s==null?null:MessageDigest.getInstance("SHA-256").digest(ClipboardSync.encode(s));
        if(!Arrays.equals(id,previous)){previous=id;revision++;}
        return revision;
    }
    @Override public String read() throws Exception {
        String s=command.run(get);
        check(!s.startsWith("Error:") && !s.startsWith("Unknown command") &&
                !s.startsWith("No shell command") && !s.startsWith("Permission Denial"),
                "clipboard command failed");
        if(s.endsWith("\n"))s=s.substring(0,s.length()-1);
        if(s.isEmpty())return null;
        ClipboardSync.encode(s);
        return s;
    }
    @Override public void write(String s) throws Exception {
        // argv is smaller than the protocol cap. Reject rather than truncate.
        check(ClipboardSync.encode(s).length<128*1024 && !s.startsWith("-"),
                "unsupported command text");
        command.run(set,s);
        check(s.equals(read()),"clipboard command did not confirm write");
    }
}
