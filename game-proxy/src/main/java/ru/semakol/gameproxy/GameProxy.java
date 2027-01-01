package ru.semakol.gameproxy;

import java.io.*;
import java.lang.instrument.*;
import java.net.*;
import java.nio.charset.StandardCharsets;
import java.security.ProtectionDomain;
import java.util.*;
import org.objectweb.asm.*;

/** Loaded only by the Minecraft JVM. Netty NIO sockets ignore JVM proxy properties. */
public final class GameProxy implements ClassFileTransformer {
    private static String mode, host, user, password;
    private static int port;

    public static void premain(String args, Instrumentation instrumentation) throws IOException {
        // The parent writes five length-prefixed fields, never credentials on the command line.
        DataInputStream in = new DataInputStream(System.in);
        mode = field(in);
        host = field(in);
        port = Integer.parseInt(field(in));
        user = field(in);
        password = field(in);
        if (!Arrays.asList("system", "http", "socks5").contains(mode))
            throw new IOException("Unknown Minecraft proxy type");
        instrumentation.addTransformer(new GameProxy());
        System.out.println("[ScamLauncher] Minecraft proxy: " + mode);
    }

    private static String field(DataInputStream in) throws IOException {
        byte[] bytes = new byte[in.readUnsignedShort()];
        in.readFully(bytes);
        return new String(bytes, StandardCharsets.UTF_8);
    }

    @Override
    public byte[] transform(ClassLoader loader, String name, Class<?> type,
                            ProtectionDomain domain, byte[] bytes) {
        if (!"io/netty/bootstrap/Bootstrap".equals(name)) return null;
        ClassReader reader = new ClassReader(bytes);
        ClassWriter writer = new ClassWriter(reader, ClassWriter.COMPUTE_MAXS);
        boolean[] patched = {false};
        reader.accept(new ClassVisitor(Opcodes.ASM9, writer) {
            @Override public MethodVisitor visitMethod(int flags, String method, String desc,
                                                       String sig, String[] errors) {
                MethodVisitor original = super.visitMethod(flags, method, desc, sig, errors);
                if (!method.equals("doConnect") || (flags & Opcodes.ACC_STATIC) == 0 ||
                    !desc.equals("(Ljava/net/SocketAddress;Ljava/net/SocketAddress;Lio/netty/channel/ChannelPromise;)V"))
                    return original;
                patched[0] = true;
                return new MethodVisitor(Opcodes.ASM9, original) {
                    @Override public void visitCode() {
                        super.visitCode();
                        visitVarInsn(Opcodes.ALOAD, 0);
                        visitVarInsn(Opcodes.ALOAD, 2);
                        visitMethodInsn(Opcodes.INVOKEINTERFACE, "io/netty/channel/ChannelPromise",
                            "channel", "()Lio/netty/channel/Channel;", true);
                        visitTypeInsn(Opcodes.INSTANCEOF, "io/netty/channel/socket/SocketChannel");
                        visitMethodInsn(Opcodes.INVOKESTATIC, "ru/semakol/gameproxy/GameProxy",
                            "route", "(Ljava/net/SocketAddress;Z)Ljava/net/SocketAddress;", false);
                        visitVarInsn(Opcodes.ASTORE, 0);
                    }
                };
            }
        }, 0);
        if (!patched[0]) {
            System.err.println("[ScamLauncher] Unsupported Netty Bootstrap; refusing a direct connection");
            return new byte[0];
        }
        return writer.toByteArray();
    }

    private static Proxy system(InetSocketAddress target) throws IOException {
        ProxySelector selector = ProxySelector.getDefault();
        if (selector == null) return Proxy.NO_PROXY;
        try {
            for (String scheme : new String[]{"socket", "https", "http"}) {
                URI uri = new URI(scheme, null, target.getHostString(), target.getPort(), null, null, null);
                List<Proxy> choices = selector.select(uri);
                if (!choices.isEmpty() && choices.get(0).type() != Proxy.Type.DIRECT)
                    return choices.get(0);
            }
            return Proxy.NO_PROXY;
        } catch (URISyntaxException e) {
            throw new IOException("Invalid server address", e);
        }
    }

    public static SocketAddress route(SocketAddress address, boolean tcp) throws IOException {
        if (!tcp || !(address instanceof InetSocketAddress)) return address;
        InetSocketAddress target = (InetSocketAddress) address;
        Proxy proxy = mode.equals("system") ? system(target) :
            new Proxy(mode.equals("http") ? Proxy.Type.HTTP : Proxy.Type.SOCKS,
                      InetSocketAddress.createUnresolved(host, port));
        if (proxy.type() == Proxy.Type.DIRECT) return address;

        // One ephemeral loopback socket per game connection, fixed destination, no public listener.
        ServerSocket local = new ServerSocket(0, 1, InetAddress.getByName("127.0.0.1"));
        local.setSoTimeout(10000);
        SocketAddress endpoint = local.getLocalSocketAddress();
        daemon(() -> {
            try (ServerSocket listener = local; Socket game = listener.accept();
                 Socket upstream = new Socket(Proxy.NO_PROXY)) {
                listener.close();
                InetSocketAddress server = (InetSocketAddress) proxy.address();
                upstream.connect(new InetSocketAddress(server.getHostString(), server.getPort()), 10000);
                upstream.setSoTimeout(10000);
                upstream.setTcpNoDelay(true);
                game.setTcpNoDelay(true);
                if (proxy.type() == Proxy.Type.HTTP) http(upstream, target);
                else socks(upstream, target);
                upstream.setSoTimeout(0);
                daemon(() -> copy(game, upstream));
                copy(upstream, game);
            } catch (IOException e) {
                System.err.println("[ScamLauncher] Minecraft proxy: " + e.getMessage());
            }
        });
        return endpoint;
    }

    private static void daemon(Runnable work) {
        Thread t = new Thread(work, "ScamLauncher game proxy");
        t.setDaemon(true);
        t.start();
    }

    private static void copy(Socket from, Socket to) {
        try {
            byte[] buf = new byte[16384];
            InputStream in = from.getInputStream();
            OutputStream out = to.getOutputStream();
            for (int n; (n = in.read(buf)) != -1;) out.write(buf, 0, n);
            to.shutdownOutput();
        } catch (IOException e) {
            try { to.close(); } catch (IOException ignored) {}
        }
    }

    private static void http(Socket s, InetSocketAddress target) throws IOException {
        String ip = target.getAddress().getHostAddress();
        String authority = (ip.indexOf(':') < 0 ? ip : "[" + ip + "]") + ":" + target.getPort();
        String auth = user.isEmpty() ? "" : "Proxy-Authorization: Basic " +
            Base64.getEncoder().encodeToString((user + ":" + password).getBytes(StandardCharsets.UTF_8)) + "\r\n";
        String request = "CONNECT " + authority + " HTTP/1.1\r\nHost: " + authority + "\r\n" + auth + "\r\n";
        s.getOutputStream().write(request.getBytes(StandardCharsets.US_ASCII));
        InputStream in = s.getInputStream();
        StringBuilder headers = new StringBuilder();
        for (int i=0; i<16384; i++) {
            int b = in.read();
            if (b < 0) throw new EOFException("HTTP CONNECT ended early");
            headers.append((char)b);
            int n = headers.length();
            if (b == '\n' && n >= 4 && headers.substring(n-4).equals("\r\n\r\n")) {
                String[] status = headers.toString().split(" ", 3);
                if (status.length < 2 || !status[1].matches("[0-9]{3}")) throw new IOException("Invalid HTTP status");
                if (status[1].charAt(0) != '2') throw new IOException("HTTP CONNECT " + status[1]);
                return;
            }
        }
        throw new IOException("Invalid HTTP CONNECT headers");
    }

    private static void socks(Socket s, InetSocketAddress target) throws IOException {
        DataInputStream in = new DataInputStream(s.getInputStream());
        DataOutputStream out = new DataOutputStream(s.getOutputStream());
        int method = user.isEmpty() ? 0 : 2;
        out.write(new byte[]{5, 1, (byte)method});
        if (in.readUnsignedByte() != 5 || in.readUnsignedByte() != method)
            throw new IOException("SOCKS5 authentication method rejected");
        if (method == 2) {
            out.writeByte(1);
            for (String value : new String[]{user,password}) {
                byte[] bytes = value.getBytes(StandardCharsets.UTF_8);
                if (bytes.length == 0 || bytes.length > 255) throw new IOException("Invalid SOCKS5 credentials");
                out.writeByte(bytes.length);
                out.write(bytes);
            }
            if (in.readUnsignedByte() != 1 || in.readUnsignedByte() != 0)
                throw new IOException("SOCKS5 authentication failed");
        }
        byte[] ip = target.getAddress().getAddress();
        out.write(new byte[]{5,1,0,(byte)(ip.length == 4 ? 1 : 4)});
        out.write(ip);
        out.writeShort(target.getPort());
        if (in.readUnsignedByte() != 5 || in.readUnsignedByte() != 0 || in.readUnsignedByte() != 0)
            throw new IOException("SOCKS5 connection rejected");
        int type = in.readUnsignedByte();
        int size = type == 1 ? 4 : type == 4 ? 16 : type == 3 ? in.readUnsignedByte() : -1;
        if (size < 0) throw new IOException("Invalid SOCKS5 reply");
        in.readFully(new byte[size+2]);
    }
}
