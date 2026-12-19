using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;

namespace TailFiles
{
    public class Stop : Exception
    {
        public int Code;
        public Stop(string message, int code) : base(message) { Code = code; }
    }

    // stdin/stdout/stderr as Windows' sshd hands them over: pipes that may
    // be opened for overlapped I/O, where a plain blocking read that has to
    // wait never completes. Every read and write here is started and then
    // waited for, which works for either kind of handle.
    public class Pipe : Stream
    {
        [DllImport("kernel32.dll")] static extern IntPtr GetStdHandle(int which);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool ReadFile(IntPtr h, IntPtr buf, int n, IntPtr done, IntPtr ov);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool WriteFile(IntPtr h, IntPtr buf, int n, IntPtr done, IntPtr ov);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetOverlappedResult(IntPtr h, IntPtr ov, out int done, bool wait);
        [DllImport("kernel32.dll", SetLastError = true)] static extern IntPtr CreateEventW(IntPtr attrs, bool manual, bool initial, IntPtr name);

        IntPtr h, ev, ov, mem = IntPtr.Zero;
        int memSize;

        public Pipe(int which)
        {
            h = GetStdHandle(which);
            ev = CreateEventW(IntPtr.Zero, true, false, IntPtr.Zero);
            ov = Marshal.AllocHGlobal(Marshal.SizeOf(typeof(System.Threading.NativeOverlapped)));
        }

        int Io(bool write, byte[] b, int off, int n)
        {
            if (n > memSize) { if (mem != IntPtr.Zero) Marshal.FreeHGlobal(mem); mem = Marshal.AllocHGlobal(n); memSize = n; }
            if (write) Marshal.Copy(b, off, mem, n);
            System.Threading.NativeOverlapped o = new System.Threading.NativeOverlapped();
            o.EventHandle = ev;
            Marshal.StructureToPtr(o, ov, false);
            bool ok = write ? WriteFile(h, mem, n, IntPtr.Zero, ov) : ReadFile(h, mem, n, IntPtr.Zero, ov);
            int e = ok ? 0 : Marshal.GetLastWin32Error(), done;
            if (e == 109 || e == 38 || e == 232) return 0;          // the other end closed
            if (e != 0 && e != 997) throw new IOException("pipe error " + e);
            if (!GetOverlappedResult(h, ov, out done, true))
            {
                e = Marshal.GetLastWin32Error();
                if (e == 109 || e == 38 || e == 232) return 0;
                throw new IOException("pipe error " + e);
            }
            if (!write && done > 0) Marshal.Copy(mem, b, off, done);
            return done;
        }

        public override int Read(byte[] b, int off, int n) { return n == 0 ? 0 : Io(false, b, off, n); }
        public override void Write(byte[] b, int off, int n)
        {
            while (n > 0)
            {
                int k = Io(true, b, off, n);
                if (k <= 0) throw new IOException("the other end closed");
                off += k; n -= k;
            }
        }
        public override bool CanRead { get { return true; } }
        public override bool CanWrite { get { return true; } }
        public override bool CanSeek { get { return false; } }
        public override long Length { get { throw new NotSupportedException(); } }
        public override long Position { get { throw new NotSupportedException(); } set { throw new NotSupportedException(); } }
        public override void Flush() { }
        public override long Seek(long o, SeekOrigin s) { throw new NotSupportedException(); }
        public override void SetLength(long v) { throw new NotSupportedException(); }
    }

    // Everything is opened relative to a folder handle this program holds
    // (NtCreateFile with a RootDirectory), never following a junction or
    // symlink (FILE_OPEN_REPARSE_POINT), and examined, read, renamed and
    // deleted through that same handle.
    public static class Agent
    {
        [StructLayout(LayoutKind.Sequential)] struct UNICODE_STRING { public ushort Length; public ushort MaximumLength; public IntPtr Buffer; }
        [StructLayout(LayoutKind.Sequential)] struct OBJECT_ATTRIBUTES { public int Length; public IntPtr RootDirectory; public IntPtr ObjectName; public uint Attributes; public IntPtr SecurityDescriptor; public IntPtr SecurityQualityOfService; }
        [StructLayout(LayoutKind.Sequential)] struct IO_STATUS_BLOCK { public IntPtr Status; public IntPtr Information; }
        [StructLayout(LayoutKind.Sequential, Pack = 4)]
        struct BY_HANDLE_FILE_INFORMATION
        {
            public uint FileAttributes; public long CreationTime; public long LastAccessTime; public long LastWriteTime;
            public uint VolumeSerialNumber; public uint FileSizeHigh; public uint FileSizeLow; public uint NumberOfLinks;
            public uint FileIndexHigh; public uint FileIndexLow;
        }
        [StructLayout(LayoutKind.Sequential)] struct FILE_ATTRIBUTE_TAG_INFO { public uint FileAttributes; public uint ReparseTag; }

        [DllImport("ntdll.dll")] static extern int NtCreateFile(out IntPtr handle, uint access, ref OBJECT_ATTRIBUTES oa, out IO_STATUS_BLOCK io, IntPtr allocation, uint attributes, uint share, uint disposition, uint options, IntPtr ea, uint eaLength);
        [DllImport("ntdll.dll")] static extern int NtQueryDirectoryFile(IntPtr handle, IntPtr ev, IntPtr apc, IntPtr ctx, out IO_STATUS_BLOCK io, IntPtr info, uint length, int cls, [MarshalAs(UnmanagedType.U1)] bool single, IntPtr name, [MarshalAs(UnmanagedType.U1)] bool restart);
        [DllImport("ntdll.dll")] static extern int NtSetInformationFile(IntPtr handle, out IO_STATUS_BLOCK io, IntPtr info, uint length, int cls);
        [DllImport("ntdll.dll")] static extern int NtClose(IntPtr handle);
        [DllImport("ntdll.dll")] static extern uint RtlNtStatusToDosError(int status);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr CreateFileW(string name, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetFileInformationByHandle(IntPtr handle, out BY_HANDLE_FILE_INFORMATION info);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetFileInformationByHandleEx(IntPtr handle, int cls, out FILE_ATTRIBUTE_TAG_INFO info, uint size);
        [DllImport("kernel32.dll", SetLastError = true, EntryPoint = "GetFileInformationByHandleEx")] static extern bool GetFileNameByHandle(IntPtr handle, int cls, byte[] info, uint size);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool SetFileTime(IntPtr handle, IntPtr creation, IntPtr access, ref long write);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool ReadFile(IntPtr handle, byte[] buffer, int count, out int read, IntPtr overlapped);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool WriteFile(IntPtr handle, byte[] buffer, int count, out int written, IntPtr overlapped);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern uint GetFinalPathNameByHandleW(IntPtr handle, StringBuilder path, uint length, uint flags);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool FlushFileBuffers(IntPtr handle);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool SetFilePointerEx(IntPtr handle, long distanceToMove, out long newFilePointer, uint moveMethod);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool SetEndOfFile(IntPtr handle);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool GetDiskFreeSpaceExW(string directoryName, out ulong freeBytesAvailable, out ulong totalNumberOfBytes, out ulong totalNumberOfFreeBytes);
        [DllImport("advapi32.dll")] static extern uint GetSecurityInfo(IntPtr handle, int objectType, uint securityInfo, out IntPtr ppsidOwner, IntPtr ppsidGroup, IntPtr ppDacl, IntPtr ppSacl, out IntPtr ppSecurityDescriptor);
        [DllImport("advapi32.dll")] static extern bool EqualSid(IntPtr pSid1, IntPtr pSid2);
        [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr hMem);

        const uint GENERIC_READ = 0x80000000, GENERIC_WRITE = 0x40000000, DELETE = 0x10000, SYNCHRONIZE = 0x100000;
        const uint READ_ATTRIBUTES = 0x80, SHARE_ALL = 7, OPEN = 1, CREATE = 2;
        const uint DIRECTORY_FILE = 1, NON_DIRECTORY_FILE = 0x40, SYNC_IO = 0x20, OPEN_REPARSE_POINT = 0x200000;
        const uint ATTR_READONLY = 1, ATTR_DIRECTORY = 0x10, ATTR_REPARSE = 0x400;
        const int NAME_COLLISION = unchecked((int)0xC0000035), NOT_FOUND = unchecked((int)0xC0000034);
        const int NO_MORE_FILES = unchecked((int)0x80000006), BUFFER_OVERFLOW = unchecked((int)0x80000005);
        const long EPOCH = 116444736000000000L;
        const int MAX_DEPTH = 512;
        const string EMPTY_SHA256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

        static Stream input;
        static byte[] inBuf = new byte[262144];
        static int inPos, inLen;
        static Stream output;

        // ------------------------------------------------------------ input
        static int Byte()
        {
            if (inPos == inLen)
            {
                inLen = input.Read(inBuf, 0, inBuf.Length);
                inPos = 0;
                if (inLen <= 0) { inLen = 0; return -1; }
            }
            return inBuf[inPos++];
        }
        static string Field()
        {
            List<byte> b = new List<byte>();
            while (true)
            {
                int c = Byte();
                if (c < 0) throw new Stop("short input", 2);
                if (c == 0) break;
                if (b.Count > 65536) throw new Stop("field too long", 2);
                b.Add((byte)c);
            }
            return new UTF8Encoding(false, true).GetString(b.ToArray());
        }
        static long Number()
        {
            string f = Field(); long n;
            if (f.Length == 0 || f.Length > 15 || !long.TryParse(f, out n) || n < 0) throw new Stop("bad number", 2);
            return n;
        }
        static void Exact(byte[] buf, int n)
        {
            int got = 0;
            while (got < n)
            {
                if (inPos == inLen)
                {
                    inLen = input.Read(inBuf, 0, inBuf.Length); inPos = 0;
                    if (inLen <= 0) { inLen = 0; throw new Stop("short input", 2); }
                }
                int take = Math.Min(n - got, inLen - inPos);
                Buffer.BlockCopy(inBuf, inPos, buf, got, take);
                inPos += take; got += take;
            }
        }

        // ----------------------------------------------------------- output
        static void Put(string s) { byte[] b = Encoding.UTF8.GetBytes(s); output.Write(b, 0, b.Length); }
        static void Rec(string type, params string[] fields)
        {
            Put(type);
            foreach (string f in fields) { Put(f); output.WriteByte(0); }
        }

        // ----------------------------------------------------------- native
        static string Why(int status)
        {
            return new System.ComponentModel.Win32Exception((int)RtlNtStatusToDosError(status)).Message;
        }

        // A single name: never a path, a stream (":") or "." / "..".
        static void CheckName(string name)
        {
            if (name.Length == 0 || name == "." || name == ".." || name.IndexOfAny(new char[] { '\\', '/', ':', '\0' }) >= 0)
                throw new Stop("bad name: " + name, 2);
        }

        static int Open(IntPtr root, string name, uint access, uint disposition, uint options, bool noFollow, out IntPtr h)
        {
            CheckName(name);
            IntPtr buf = Marshal.StringToHGlobalUni(name);
            IntPtr us = Marshal.AllocHGlobal(Marshal.SizeOf(typeof(UNICODE_STRING)));
            try
            {
                UNICODE_STRING u; u.Length = (ushort)(name.Length * 2); u.MaximumLength = u.Length; u.Buffer = buf;
                Marshal.StructureToPtr(u, us, false);
                OBJECT_ATTRIBUTES oa = new OBJECT_ATTRIBUTES();
                oa.Length = Marshal.SizeOf(typeof(OBJECT_ATTRIBUTES));
                oa.RootDirectory = root; oa.ObjectName = us; oa.Attributes = 0x40; // case-insensitive, as Windows names are
                IO_STATUS_BLOCK io;
                return NtCreateFile(out h, access | SYNCHRONIZE, ref oa, out io, IntPtr.Zero, 0x80, SHARE_ALL, disposition,
                                    options | SYNC_IO | (noFollow ? OPEN_REPARSE_POINT : 0), IntPtr.Zero, 0);
            }
            finally { Marshal.FreeHGlobal(us); Marshal.FreeHGlobal(buf); }
        }

        static string WinPath(string p)
        {
            if (p.Length >= 3 && p[0] == '/' && p[2] == ':') p = p.Substring(1);
            return p.Replace('/', '\\');
        }

        // Convert a validated absolute drive path (C:\...) to Win32 extended-length
        // DOS spelling (\\?\C:\...) so CreateFileW bypasses the 260-char MAX_PATH limit
        // without calling .NET Framework 4.x System.IO.Path APIs (Audit Bug #21).
        static string NormalizeDrivePath(string raw)
        {
            string p = WinPath(raw ?? "");
            if (p.StartsWith("\\\\?\\", StringComparison.Ordinal)) p = p.Substring(4);
            if (p.Length < 2 || !char.IsLetter(p[0]) || p[1] != ':')
                throw new Stop("Path must be an absolute drive path: " + raw, 4);
            string drive = p.Substring(0, 2);
            string rest = p.Length > 2 ? p.Substring(2) : "\\";
            if (!rest.StartsWith("\\", StringComparison.Ordinal))
                throw new Stop("Path must be an absolute drive path: " + raw, 4);
            List<string> segs = new List<string>();
            foreach (string part in rest.Split(new char[] { '\\' }, StringSplitOptions.RemoveEmptyEntries))
            {
                if (part == ".") continue;
                if (part == "..")
                {
                    if (segs.Count == 0) throw new Stop("Path escapes drive root: " + raw, 4);
                    segs.RemoveAt(segs.Count - 1);
                }
                else segs.Add(part);
            }
            if (segs.Count == 0) return drive + "\\";
            return drive + "\\" + string.Join("\\", segs.ToArray());
        }

        static string ExtendedWinPath(string p)
        {
            if (p.StartsWith("\\\\?\\", StringComparison.Ordinal)) return p;
            if (p.Length >= 3 && char.IsLetter(p[0]) && p[1] == ':' && p[2] == '\\')
                return "\\\\?\\" + p;
            return p;
        }

        static void SplitDriveParentLeaf(string full, out string parent, out string leaf)
        {
            string trimmed = full.TrimEnd('\\');
            int idx = trimmed.LastIndexOf('\\');
            if (idx < 2 || idx >= trimmed.Length - 1)
                throw new Stop("Refusing to delete " + full, 5);
            parent = idx == 2 ? trimmed.Substring(0, 3) : trimmed.Substring(0, idx);
            leaf = trimmed.Substring(idx + 1);
        }

        static IntPtr Top(string path)
        {
            string norm = NormalizeDrivePath(path);
            IntPtr h = CreateFileW(ExtendedWinPath(norm), GENERIC_READ, SHARE_ALL, IntPtr.Zero, 3, 0x02000000, IntPtr.Zero);
            if (h == new IntPtr(-1)) throw new Stop("Can't open " + path + ": " + new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error()).Message, 3);
            Info i = Examine(h);
            if (!i.Dir) { NtClose(h); throw new Stop(path + " isn't a folder", 3); }
            return h;
        }

        class Info { public bool Dir, Link, Reparse, ReadOnly; public long Size, Mtime; public uint Volume, IdHigh, IdLow; }

        static Info Examine(IntPtr h)
        {
            BY_HANDLE_FILE_INFORMATION b;
            if (!GetFileInformationByHandle(h, out b)) throw new Stop("Can't examine an item", 6);
            FILE_ATTRIBUTE_TAG_INFO t;
            if (!GetFileInformationByHandleEx(h, 9, out t, 8)) t.ReparseTag = 0;
            Info i = new Info();
            i.Reparse = (b.FileAttributes & ATTR_REPARSE) != 0;
            // Junctions and symlinks are "name surrogates": they stand for
            // another path. Other reparse points (OneDrive files, dedup) are
            // the item itself.
            i.Link = i.Reparse && (t.ReparseTag & 0x20000000) != 0;
            i.Dir = (b.FileAttributes & ATTR_DIRECTORY) != 0;
            i.ReadOnly = (b.FileAttributes & ATTR_READONLY) != 0;
            i.Size = ((long)b.FileSizeHigh << 32) | b.FileSizeLow;
            i.Mtime = Math.Max(0, (b.LastWriteTime - EPOCH) / 10000000L);
            i.Volume = b.VolumeSerialNumber; i.IdHigh = b.FileIndexHigh; i.IdLow = b.FileIndexLow;
            return i;
        }

        static bool Same(Info a, Info b) { return a.Volume == b.Volume && a.IdHigh == b.IdHigh && a.IdLow == b.IdLow; }

        static List<string> Names(IntPtr dir)
        {
            List<string> names = new List<string>();
            IntPtr buf = Marshal.AllocHGlobal(65536);
            try
            {
                bool restart = true;
                while (true)
                {
                    IO_STATUS_BLOCK io;
                    int st = NtQueryDirectoryFile(dir, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, out io, buf, 65536, 12, false, IntPtr.Zero, restart);
                    restart = false;
                    if (st == NO_MORE_FILES) break;
                    if (st < 0) throw new Stop("Can't list a folder: " + Why(st), 6);
                    int off = 0;
                    while (true)
                    {
                        int next = Marshal.ReadInt32(buf, off);
                        int len = Marshal.ReadInt32(buf, off + 8);
                        string n = Marshal.PtrToStringUni(IntPtr.Add(buf, off + 12), len / 2);
                        if (n != "." && n != "..") names.Add(n);
                        if (next == 0) break;
                        off += next;
                    }
                }
            }
            finally { Marshal.FreeHGlobal(buf); }
            names.Sort(StringComparer.Ordinal);
            return names;
        }

        // Rename the object `h` holds to `name` inside the folder `dir` holds.
        // A replacing rename uses FileRenameInformationEx with POSIX
        // semantics: it succeeds while other handles hold the destination
        // open under delete sharing, those handles keep reading the old
        // bytes, and later opens of the name see this file. The name given
        // by the caller is used exactly (RealName keeps the destination's
        // own spelling). Systems or disks without that information class,
        // and handles that do not share deletion, fail the rename; the
        // caller keeps its staged temp and never touches the destination.
        // A non-replacing rename keeps the classic information class and
        // its collision refusal unchanged.
        static int RenameTo(IntPtr h, IntPtr dir, string name, bool replace)
        {
            CheckName(name);
            int n = name.Length * 2, off = 2 * IntPtr.Size + 4, size = off + n + 2;
            IntPtr buf = Marshal.AllocHGlobal(size);
            try
            {
                for (int k = 0; k < size; k++) Marshal.WriteByte(buf, k, 0);
                Marshal.WriteInt32(buf, 0, replace ? 3 : 0); // DWORD flags: REPLACE_IF_EXISTS | POSIX_SEMANTICS
                Marshal.WriteIntPtr(buf, IntPtr.Size, dir);
                Marshal.WriteInt32(buf, 2 * IntPtr.Size, n);
                Marshal.Copy(name.ToCharArray(), 0, IntPtr.Add(buf, off), name.Length);
                IO_STATUS_BLOCK io;
                return NtSetInformationFile(h, out io, buf, (uint)size, replace ? 65 : 10);
            }
            finally { Marshal.FreeHGlobal(buf); }
        }

        // Delete the object `h` holds (opened with DELETE).
        static int Unlink(IntPtr h)
        {
            IntPtr buf = Marshal.AllocHGlobal(4);
            try
            {
                IO_STATUS_BLOCK io;
                Marshal.WriteInt32(buf, 0, 1 | 2 | 0x10); // delete, POSIX semantics, ignore read-only
                int st = NtSetInformationFile(h, out io, buf, 4, 64);
                if (st >= 0) return st;
                Marshal.WriteByte(buf, 0, 1);              // older systems and disks
                return NtSetInformationFile(h, out io, buf, 1, 13);
            }
            finally { Marshal.FreeHGlobal(buf); }
        }

        // Remove everything inside the folder `h` holds, through handles; a
        // junction or symlink is removed itself, never entered.
        static void Empty(IntPtr h, int depth)
        {
            if (depth > MAX_DEPTH) throw new Stop("folders nested too deeply", 6);
            foreach (string n in Names(h))
            {
                IntPtr c;
                int st = Open(h, n, DELETE | GENERIC_READ, OPEN, 0, true, out c);
                if (st < 0) throw new Stop("Can't delete " + n + ": " + Why(st), 1);
                try
                {
                    Info i = Examine(c);
                    if (i.Dir && !i.Link) Empty(c, depth + 1);
                    st = Unlink(c);
                    if (st < 0) throw new Stop("Can't delete " + n + ": " + Why(st), 1);
                }
                finally { NtClose(c); }
            }
        }

        static void SetTime(IntPtr h, long mtime)
        {
            long clamped = mtime < 0 ? 0 : (mtime > 910692730085L ? 910692730085L : mtime);
            long ft = clamped * 10000000L + EPOCH;
            SetFileTime(h, IntPtr.Zero, IntPtr.Zero, ref ft);
        }

        // ------------------------------------------------------------- send
        static long SizeAt(IntPtr parent, string name, int depth)
        {
            IntPtr h;
            if (depth > MAX_DEPTH || Open(parent, name, GENERIC_READ, OPEN, 0, true, out h) < 0) return 0;
            try
            {
                Info i = Examine(h);
                if (i.Link) return 0;
                if (!i.Dir) return i.Size;
                long t = 0;
                foreach (string n in Names(h)) t += SizeAt(h, n, depth + 1);
                return t;
            }
            finally { NtClose(h); }
        }

        static bool Sendable(string n)
        {
            foreach (char c in n) if (c < 32 || c == 127 || char.IsSurrogate(c)) return false;
            return true;
        }

        static void SendAt(IntPtr parent, string name, string rel, int depth)
        {
            if (depth > MAX_DEPTH) throw new Stop(rel + " has folders nested more than 512 deep", 6);
            IntPtr h;
            int st = Open(parent, name, GENERIC_READ, OPEN, 0, true, out h);
            if (st < 0) throw new Stop(rel + " changed while it was being copied (" + Why(st) + ")", 6);
            try
            {
                Info i = Examine(h);
                if (i.Link) { Put("S"); return; }
                if (i.Dir)
                {
                    Rec("D", rel, "493", i.Mtime.ToString());
                    foreach (string n in Names(h))
                    {
                        if (!Sendable(n)) { Put("S"); continue; }
                        SendAt(h, n, rel + "/" + n, depth + 1);
                    }
                    return;
                }
                IntPtr data = h;
                if (i.Reparse)
                {
                    // e.g. a OneDrive file: open it normally so its content
                    // is read, and only if it is still the same file.
                    st = Open(parent, name, GENERIC_READ, OPEN, NON_DIRECTORY_FILE, false, out data);
                    if (st < 0) throw new Stop("Can't read " + rel + " (" + Why(st) + ")", 6);
                    if (!Same(Examine(data), i)) { NtClose(data); throw new Stop(rel + " changed while it was being copied", 6); }
                }
                try
                {
                    long left = i.Size;
                    Rec("F", rel, i.ReadOnly ? "292" : "420", i.Mtime.ToString(), left.ToString());
                    byte[] buf = new byte[262144];
                    while (left > 0)
                    {
                        int got;
                        if (!ReadFile(data, buf, (int)Math.Min(left, buf.Length), out got, IntPtr.Zero) || got <= 0)
                            throw new Stop(rel + " got shorter while it was being copied", 6);
                        output.Write(buf, 0, got);
                        left -= got;
                    }
                }
                finally { if (data != h) NtClose(data); }
            }
            finally { NtClose(h); }
        }

        static int CmdSend()
        {
            string parent = Field(); long count = Number();
            List<string> names = new List<string>();
            for (long k = 0; k < count; k++) names.Add(Field());
            IntPtr P = Top(parent);
            long total = 0;
            foreach (string n in names) total += SizeAt(P, n, 0);
            Rec("T", total.ToString());
            foreach (string n in names) SendAt(P, n, n, 0);
            Put("Z");
            return 0;
        }

        // ------------------------------------------------------------- recv
        // Each top-level item (and each new item inside a folder being
        // merged) is created exclusively under a temporary name in the folder
        // it belongs in, filled through held handles, then renamed by handle
        // to its real name, refusing to replace anything (or, with Replace,
        // replacing a file or link atomically). It is never looked up by name
        // again, and lands with that folder's inherited permissions.
        class Frame
        {
            public string Rel; public IntPtr H; public bool New, Skip;
            public IntPtr Parent; public string Final; public long Mtime; public bool Temp;
        }

        static List<string> conflicts = new List<string>(), errors = new List<string>();
        static List<IntPtr> temps = new List<IntPtr>();
        static string tag;
        static int counter;

        static string TempName() { counter++; return tag + "-" + counter; }

        static void Finish(Frame f, bool replace)
        {
            if (f.Skip) return;
            if (f.New)
            {
                SetTime(f.H, f.Mtime);
                if (f.Temp)
                {
                    int st = RenameTo(f.H, f.Parent, f.Final, false);
                    if (st < 0)
                    {
                        (st == NAME_COLLISION ? conflicts : errors).Add(f.Rel);
                        Empty(f.H, 0); Unlink(f.H);
                    }
                    temps.Remove(f.H);
                }
            }
            if (f.Rel != "") NtClose(f.H);
        }

        // The name an item in `dir` matching `name` (any case) really has, so
        // replacing it keeps its spelling as Explorer does; `name` if none.
        static string RealName(IntPtr dir, string name)
        {
            IntPtr e;
            if (Open(dir, name, READ_ATTRIBUTES, OPEN, 0, true, out e) < 0) return name;
            try
            {
                byte[] b = new byte[4 + 65536];
                if (!GetFileNameByHandle(e, 24, b, (uint)b.Length)) return name;  // FileNormalizedNameInfo
                int n = BitConverter.ToInt32(b, 0);
                if (n <= 0 || n > b.Length - 4) return name;
                string full = Encoding.Unicode.GetString(b, 4, n);
                string last = full.Substring(full.LastIndexOf('\\') + 1);
                return string.Equals(last, name, StringComparison.OrdinalIgnoreCase) ? last : name;
            }
            finally { NtClose(e); }
        }

        static string CaseClash(string p)
        {
            return "Can't copy " + p + " to Windows: another item in its folder has the same name apart from "
                 + "upper and lower case, which Windows treats as the same name";
        }

        static void Drain(long n)
        {
            byte[] buf = new byte[262144];
            while (n > 0) { int k = (int)Math.Min(n, buf.Length); Exact(buf, k); n -= k; }
        }

        static string HexLower(byte[] bytes)
        {
            char[] hex = new char[bytes.Length * 2];
            const string digits = "0123456789abcdef";
            for (int i = 0; i < bytes.Length; i++)
            {
                int v = bytes[i];
                hex[i * 2] = digits[v >> 4];
                hex[i * 2 + 1] = digits[v & 0xF];
            }
            return new string(hex);
        }

        static void EmitProgress(long bytes)
        {
            Rec("P", bytes.ToString());
            output.Flush();
        }

        static void EmitAck(string rel)
        {
            Rec("O", rel);
            output.Flush();
        }

        static void EmitNack(bool v2, string rel, string msg)
        {
            if (!v2) return;
            Rec("N", rel, msg);
            output.Flush();
        }

        static void MaybeHeartbeat(bool v2, Stopwatch hb, ref long lastHbMs, long placedBytes)
        {
            long intervalMs = v2 ? 1000L : 5000L;
            long elapsed = hb.ElapsedMilliseconds;
            if (elapsed - lastHbMs >= intervalMs)
            {
                lastHbMs = elapsed;
                EmitProgress(placedBytes);
            }
        }

        static bool ValidTxid(string tx)
        {
            if (string.IsNullOrEmpty(tx) || tx == "." || tx == "..") return false;
            return System.Text.RegularExpressions.Regex.IsMatch(tx, "^[0-9A-Za-z._-]{8,128}$");
        }

        static bool ValidSha256Hex(string hex)
        {
            if (string.IsNullOrEmpty(hex)) return false;
            return System.Text.RegularExpressions.Regex.IsMatch(hex, "^[0-9a-fA-F]{64}$");
        }

        static bool SidMatches(IntPtr ownerSid, SecurityIdentifier sid)
        {
            if (sid == null) return false;
            byte[] raw = new byte[sid.BinaryLength];
            sid.GetBinaryForm(raw, 0);
            IntPtr ptr = Marshal.AllocHGlobal(raw.Length);
            try
            {
                Marshal.Copy(raw, 0, ptr, raw.Length);
                return EqualSid(ownerSid, ptr);
            }
            finally { Marshal.FreeHGlobal(ptr); }
        }

        static bool IsOwnedByCurrentUser(IntPtr h)
        {
            IntPtr ownerSid = IntPtr.Zero;
            IntPtr sd = IntPtr.Zero;
            uint rc = GetSecurityInfo(h, 1, 1, out ownerSid, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, out sd);
            if (rc != 0 || ownerSid == IntPtr.Zero)
            {
                if (sd != IntPtr.Zero) LocalFree(sd);
                return false;
            }
            try
            {
                using (WindowsIdentity id = WindowsIdentity.GetCurrent())
                {
                    if (id == null) return false;
                    return SidMatches(ownerSid, id.User) || SidMatches(ownerSid, id.Owner);
                }
            }
            finally { if (sd != IntPtr.Zero) LocalFree(sd); }
        }

        static void WriteTxidMarker(IntPtr S, string txid)
        {
            if (!ValidTxid(txid)) throw new Stop("invalid resumable txid", 2);
            IntPtr th;
            int st = Open(S, ".tailfiles-txid", GENERIC_WRITE | GENERIC_READ | DELETE, CREATE, NON_DIRECTORY_FILE, true, out th);
            if (st < 0) throw new Stop("Can't write stage txid marker (" + Why(st) + ")", 3);
            try
            {
                byte[] data = Encoding.UTF8.GetBytes(txid + "\n");
                int w;
                if (!WriteFile(th, data, data.Length, out w, IntPtr.Zero) || w != data.Length)
                    throw new Stop("Can't write stage txid marker: " + new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error()).Message, 3);
                FlushFileBuffers(th);
            }
            finally { NtClose(th); }
        }

        static bool CheckResumableTxid(IntPtr S, string txid)
        {
            if (!ValidTxid(txid)) return false;
            IntPtr th;
            int st = Open(S, ".tailfiles-txid", GENERIC_READ, OPEN, NON_DIRECTORY_FILE, true, out th);
            if (st < 0) return false;
            try
            {
                Info info = Examine(th);
                if (info.Dir || info.Link || info.Size > 256) return false;
                byte[] buf = new byte[256];
                int got;
                if (!ReadFile(th, buf, buf.Length, out got, IntPtr.Zero)) return false;
                string text = Encoding.UTF8.GetString(buf, 0, got).TrimEnd('\r', '\n');
                return string.Equals(text, txid, StringComparison.Ordinal);
            }
            finally { NtClose(th); }
        }

        static void ParseRecvOpts(string rawOpts, string stageName, ref bool v2, ref bool v2Ack, ref bool resumable, ref string txid)
        {
            if (string.IsNullOrEmpty(rawOpts)) return;
            string[] parts = rawOpts.Split(',');
            for (int i = 0; i < parts.Length; i++)
            {
                string tok = parts[i].Trim();
                if (tok.Length == 0) continue;
                if (tok == "v2") { v2 = true; }
                else if (tok == "ack") { v2 = true; v2Ack = true; }
                else if (tok == "resumable")
                {
                    resumable = true;
                    if (string.IsNullOrEmpty(txid)) txid = stageName;
                }
                else if (tok.StartsWith("resumable=", StringComparison.Ordinal))
                {
                    string tx = tok.Substring(10);
                    if (!ValidTxid(tx)) throw new Stop("invalid resumable txid", 2);
                    resumable = true;
                    txid = tx;
                }
                else throw new Stop("unknown recv option: " + tok, 2);
            }
        }

        static void WriteData(IntPtr h, long n, string rel)
        {
            byte[] buf = new byte[262144];
            while (n > 0)
            {
                int k = (int)Math.Min(n, buf.Length), w;
                Exact(buf, k);
                if (!WriteFile(h, buf, k, out w, IntPtr.Zero) || w != k)
                    throw new Stop("Can't write " + rel + ": " + new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error()).Message, 1);
                n -= k;
            }
        }

        static string WriteDataHashed(IntPtr h, long n, string rel, SHA256 sha)
        {
            byte[] buf = new byte[262144];
            while (n > 0)
            {
                if (inPos == inLen)
                {
                    inLen = input.Read(inBuf, 0, inBuf.Length);
                    inPos = 0;
                    if (inLen <= 0) { inLen = 0; throw new Stop("short input", 2); }
                }
                int k = (int)Math.Min(n, (long)(inLen - inPos));
                Buffer.BlockCopy(inBuf, inPos, buf, 0, k);
                inPos += k;
                sha.TransformBlock(buf, 0, k, null, 0);
                int w;
                if (!WriteFile(h, buf, k, out w, IntPtr.Zero) || w != k)
                    throw new Stop("Can't write " + rel + ": " + new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error()).Message, 1);
                n -= k;
            }
            sha.TransformFinalBlock(new byte[0], 0, 0);
            return HexLower(sha.Hash);
        }

        class PendingV2File
        {
            public IntPtr H;
            public IntPtr ParentDir;
            public string Name;
            public string Rel;
            public bool Temp;
            public string ShaHex;
            public bool Verified;
            public bool Acked;
            public long Size;
        }

        static void CommitPendingV2(PendingV2File pf, bool replace, bool v2Ack)
        {
            if (pf == null) return;
            try
            {
                if (pf.Temp)
                {
                    int st = RenameTo(pf.H, pf.ParentDir, replace ? RealName(pf.ParentDir, pf.Name) : pf.Name, replace);
                    if (st < 0)
                    {
                        (st == NAME_COLLISION || replace ? conflicts : errors).Add(pf.Rel);
                        Unlink(pf.H);
                    }
                    else if (v2Ack && !pf.Acked)
                    {
                        EmitAck(pf.Rel);
                        pf.Acked = true;
                    }
                    temps.Remove(pf.H);
                }
                else if (v2Ack && !pf.Acked)
                {
                    EmitAck(pf.Rel);
                    pf.Acked = true;
                }
            }
            finally { NtClose(pf.H); }
        }

        static void PlaceResumable(IntPtr sh, IntPtr dh, string rel, bool replace, bool v2, int depth, Stopwatch hb, ref long lastHbMs, ref long placedBytes)
        {
            foreach (string n in Names(sh))
            {
                if (rel == "" && n == ".tailfiles-txid") continue;
                MaybeHeartbeat(v2, hb, ref lastHbMs, placedBytes);
                string r = rel == "" ? n : rel + "/" + n;
                IntPtr srcH;
                int st = Open(sh, n, DELETE | GENERIC_READ, OPEN, 0, true, out srcH);
                if (st < 0) { errors.Add(r); continue; }
                try
                {
                    Info mi = Examine(srcH);
                    int rst = RenameTo(srcH, dh, n, false);
                    if (rst >= 0)
                    {
                        if (!mi.Dir)
                        {
                            placedBytes += mi.Size;
                            if (v2) EmitAck(r);
                        }
                        continue;
                    }
                    if (rst != NAME_COLLISION) { errors.Add(r); continue; }
                    if (!replace) { conflicts.Add(r); continue; }
                    IntPtr dstH;
                    int dstSt = Open(dh, n, GENERIC_READ, OPEN, 0, true, out dstH);
                    if (dstSt < 0) { conflicts.Add(r); continue; }
                    try
                    {
                        Info ti = Examine(dstH);
                        if (mi.Dir && !mi.Link && ti.Dir && !ti.Link && depth < MAX_DEPTH)
                        {
                            PlaceResumable(srcH, dstH, r, true, v2, depth + 1, hb, ref lastHbMs, ref placedBytes);
                        }
                        else if (!mi.Dir && !ti.Dir)
                        {
                            int r2 = RenameTo(srcH, dh, RealName(dh, n), true);
                            if (r2 >= 0)
                            {
                                placedBytes += mi.Size;
                                if (v2) EmitAck(r);
                            }
                            else { conflicts.Add(r); }
                        }
                        else { conflicts.Add(r); }
                    }
                    finally { NtClose(dstH); }
                }
                finally { NtClose(srcH); }
            }
        }

        static int CmdRecvResumable(string dst, bool replace, bool v2, bool v2Ack, string txid)
        {
            IntPtr D = Top(dst);
            IntPtr S = IntPtr.Zero;
            bool createdStage = false;
            bool stageReady = false;
            bool explicitCancel = false;
            IntPtr activeFile = IntPtr.Zero;
            List<Frame> stack = new List<Frame>();
            PendingV2File lastFile = null;
            try
            {
                int st = Open(D, tag, GENERIC_READ | GENERIC_WRITE | DELETE, CREATE, DIRECTORY_FILE, true, out S);
                if (st >= 0)
                {
                    createdStage = true;
                    Info si = Examine(S);
                    if (!si.Dir || si.Link || !IsOwnedByCurrentUser(S))
                        throw new Stop("The new stage folder in " + dst + " failed ownership check", 6);
                    WriteTxidMarker(S, txid);
                    stageReady = true;
                }
                else if (st == NAME_COLLISION)
                {
                    st = Open(D, tag, GENERIC_READ | GENERIC_WRITE | DELETE, OPEN, DIRECTORY_FILE, true, out S);
                    if (st < 0) throw new Stop("Existing stage in " + dst + " cannot be reopened (" + Why(st) + ")", 6);
                    Info si = Examine(S);
                    if (!si.Dir || si.Link || !IsOwnedByCurrentUser(S) || !CheckResumableTxid(S, txid))
                        throw new Stop("Existing stage in " + dst + " failed resumable txid/owner verification", 6);
                    stageReady = true;
                }
                else
                {
                    throw new Stop("Can't write to " + dst + " (" + Why(st) + ")", 3);
                }
                Frame top = new Frame(); top.Rel = ""; top.H = S;
                stack.Add(top);
                while (true)
                {
                    int t = Byte();
                    if (t < 0) throw new Stop("short input", 2);
                    if (t == 'X') { explicitCancel = true; throw new Stop("cancelled", 3); }
                    if (t == 'H')
                    {
                        string hex = Field().Trim();
                        if (!ValidSha256Hex(hex)) throw new Stop("bad checksum record", 2);
                        if (lastFile == null || lastFile.Verified) throw new Stop("unexpected checksum record", 2);
                        if (!string.Equals(hex, lastFile.ShaHex, StringComparison.OrdinalIgnoreCase))
                        {
                            string badRel = lastFile.Rel;
                            IntPtr bh;
                            if (Open(lastFile.ParentDir, lastFile.Name, DELETE | READ_ATTRIBUTES, OPEN, NON_DIRECTORY_FILE, true, out bh) >= 0)
                            {
                                try { Unlink(bh); } catch { }
                                NtClose(bh);
                            }
                            lastFile = null;
                            EmitNack(v2, badRel, "sha256 mismatch");
                            throw new Stop("sha256 checksum mismatch for " + badRel, 11);
                        }
                        lastFile.Verified = true;
                        if (v2Ack && !lastFile.Acked) { EmitAck(lastFile.Rel); lastFile.Acked = true; }
                        continue;
                    }
                    if (lastFile != null)
                    {
                        if (v2Ack && !lastFile.Acked) { EmitAck(lastFile.Rel); lastFile.Acked = true; }
                        lastFile = null;
                    }
                    if (t == 'M')
                    {
                        string opt = Field().TrimEnd('\r', '\n');
                        bool rDummy = true;
                        ParseRecvOpts(opt, tag, ref v2, ref v2Ack, ref rDummy, ref txid);
                        continue;
                    }
                    if (t == 'Z') break;
                    string p = Field();
                    int slash = p.LastIndexOf('/');
                    string par = slash < 0 ? "" : p.Substring(0, slash), name = p.Substring(slash + 1);
                    CheckName(name);
                    if (par == "" && name == ".tailfiles-txid") throw new Stop("reserved stage name", 2);
                    while (stack.Count > 1 && stack[stack.Count - 1].Rel != par)
                    {
                        Frame doneDir = stack[stack.Count - 1];
                        SetTime(doneDir.H, doneDir.Mtime);
                        NtClose(doneDir.H);
                        stack.RemoveAt(stack.Count - 1);
                    }
                    Frame P = stack[stack.Count - 1];
                    if (P.Rel != par) throw new Stop("out of order: " + p, 2);
                    if (t == 'D')
                    {
                        long mode = Number(), mt = Number();
                        if (stack.Count > MAX_DEPTH) throw new Stop(p + " has folders nested more than 512 deep", 2);
                        IntPtr dh;
                        int dstSt = Open(P.H, name, GENERIC_READ | GENERIC_WRITE | DELETE, CREATE, DIRECTORY_FILE, true, out dh);
                        if (dstSt == NAME_COLLISION)
                        {
                            dstSt = Open(P.H, name, GENERIC_READ | GENERIC_WRITE | DELETE, OPEN, DIRECTORY_FILE, true, out dh);
                            if (dstSt < 0) throw new Stop("Can't reopen staged " + p + " (" + Why(dstSt) + ")", 6);
                            Info di = Examine(dh);
                            if (!di.Dir || di.Link) { NtClose(dh); throw new Stop("Staged " + p + " is not a folder", 6); }
                        }
                        else if (dstSt < 0)
                        {
                            throw new Stop("Can't create " + p + " (" + Why(dstSt) + ")", 1);
                        }
                        Frame f = new Frame(); f.Rel = p; f.H = dh; f.Mtime = mt;
                        stack.Add(f);
                    }
                    else if (t == 'F')
                    {
                        long mode = Number(), mt = Number(), size = Number();
                        IntPtr h;
                        int fst = Open(P.H, name, GENERIC_WRITE | GENERIC_READ | DELETE, CREATE, NON_DIRECTORY_FILE, true, out h);
                        if (fst == NAME_COLLISION)
                        {
                            IntPtr oldH;
                            int ost = Open(P.H, name, DELETE | READ_ATTRIBUTES, OPEN, NON_DIRECTORY_FILE, true, out oldH);
                            if (ost < 0) throw new Stop("Can't replace staged " + p + " (" + Why(ost) + ")", 6);
                            Info oi = Examine(oldH);
                            if (oi.Dir || oi.Link) { NtClose(oldH); throw new Stop("Staged " + p + " is not a file", 6); }
                            int ust = Unlink(oldH);
                            NtClose(oldH);
                            if (ust < 0) throw new Stop("Can't replace staged " + p + " (" + Why(ust) + ")", 1);
                            fst = Open(P.H, name, GENERIC_WRITE | GENERIC_READ | DELETE, CREATE, NON_DIRECTORY_FILE, true, out h);
                        }
                        if (fst < 0) throw new Stop("Can't create " + p + " (" + Why(fst) + ")", 1);
                        activeFile = h;
                        string shaHex;
                        using (SHA256 sha = SHA256.Create())
                        {
                            shaHex = WriteDataHashed(h, size, p, sha);
                        }
                        SetTime(h, mt);
                        activeFile = IntPtr.Zero;
                        NtClose(h);
                        PendingV2File pf = new PendingV2File();
                        pf.ParentDir = P.H; pf.Name = name; pf.Rel = p; pf.ShaHex = shaHex; pf.Size = size;
                        lastFile = pf;
                    }
                    else if (t == 'R')
                    {
                        long mode = Number(), mt = Number(), offset = Number(), remaining = Number();
                        string prefixHex = Field().Trim();
                        if (!ValidSha256Hex(prefixHex)) throw new Stop("bad resume prefix hash", 2);
                        IntPtr h;
                        string shaHex;
                        using (SHA256 fullSha = SHA256.Create())
                        {
                            if (offset == 0)
                            {
                                if (!string.Equals(prefixHex, EMPTY_SHA256, StringComparison.OrdinalIgnoreCase))
                                {
                                    EmitNack(v2, p, "prefix sha256 mismatch");
                                    throw new Stop("resume prefix sha256 mismatch for " + p, 12);
                                }
                                int fst = Open(P.H, name, GENERIC_WRITE | GENERIC_READ | DELETE, CREATE, NON_DIRECTORY_FILE, true, out h);
                                if (fst == NAME_COLLISION)
                                {
                                    IntPtr oldH;
                                    int ost = Open(P.H, name, DELETE | READ_ATTRIBUTES, OPEN, NON_DIRECTORY_FILE, true, out oldH);
                                    if (ost < 0) throw new Stop("Can't replace staged " + p + " (" + Why(ost) + ")", 6);
                                    Info oi = Examine(oldH);
                                    if (oi.Dir || oi.Link) { NtClose(oldH); throw new Stop("Staged " + p + " is not a file", 6); }
                                    int ust = Unlink(oldH);
                                    NtClose(oldH);
                                    if (ust < 0) throw new Stop("Can't replace staged " + p + " (" + Why(ust) + ")", 1);
                                    fst = Open(P.H, name, GENERIC_WRITE | GENERIC_READ | DELETE, CREATE, NON_DIRECTORY_FILE, true, out h);
                                }
                                if (fst < 0) throw new Stop("Can't create " + p + " (" + Why(fst) + ")", 1);
                            }
                            else
                            {
                                int fst = Open(P.H, name, GENERIC_READ | GENERIC_WRITE | DELETE, OPEN, NON_DIRECTORY_FILE, true, out h);
                                if (fst < 0)
                                {
                                    EmitNack(v2, p, "missing staged file for resume");
                                    throw new Stop("resume prefix mismatch: missing " + p, 12);
                                }
                                Info info = Examine(h);
                                if (info.Dir || info.Link || info.Size < offset)
                                {
                                    NtClose(h);
                                    EmitNack(v2, p, "staged file shorter than resume offset");
                                    throw new Stop("resume prefix mismatch: " + p + " shorter than offset", 12);
                                }
                                using (SHA256 prefixSha = SHA256.Create())
                                {
                                    byte[] rbuf = new byte[262144];
                                    long toRead = offset;
                                    while (toRead > 0)
                                    {
                                        int want = (int)Math.Min(toRead, rbuf.Length), got;
                                        if (!ReadFile(h, rbuf, want, out got, IntPtr.Zero) || got <= 0)
                                        {
                                            NtClose(h);
                                            EmitNack(v2, p, "unexpected EOF verifying resume prefix");
                                            throw new Stop("resume prefix mismatch: unexpected EOF on " + p, 12);
                                        }
                                        prefixSha.TransformBlock(rbuf, 0, got, null, 0);
                                        fullSha.TransformBlock(rbuf, 0, got, null, 0);
                                        toRead -= got;
                                    }
                                    prefixSha.TransformFinalBlock(new byte[0], 0, 0);
                                    string gotPrefix = HexLower(prefixSha.Hash);
                                    if (!string.Equals(gotPrefix, prefixHex, StringComparison.OrdinalIgnoreCase))
                                    {
                                        NtClose(h);
                                        EmitNack(v2, p, "prefix sha256 mismatch");
                                        throw new Stop("resume prefix sha256 mismatch for " + p, 12);
                                    }
                                }
                                long newPos;
                                if (!SetFilePointerEx(h, offset, out newPos, 0) || newPos != offset)
                                {
                                    NtClose(h);
                                    throw new Stop("Can't seek " + p, 1);
                                }
                                if (info.Size > offset && !SetEndOfFile(h))
                                {
                                    NtClose(h);
                                    throw new Stop("Can't truncate " + p, 1);
                                }
                            }
                            activeFile = h;
                            shaHex = WriteDataHashed(h, remaining, p, fullSha);
                        }
                        SetTime(h, mt);
                        activeFile = IntPtr.Zero;
                        NtClose(h);
                        PendingV2File pf = new PendingV2File();
                        pf.ParentDir = P.H; pf.Name = name; pf.Rel = p; pf.ShaHex = shaHex; pf.Size = offset + remaining;
                        lastFile = pf;
                    }
                    else throw new Stop("bad record", 2);
                }
                if (lastFile != null)
                {
                    if (v2Ack && !lastFile.Acked) { EmitAck(lastFile.Rel); lastFile.Acked = true; }
                    lastFile = null;
                }
                while (stack.Count > 1)
                {
                    Frame doneDir = stack[stack.Count - 1];
                    SetTime(doneDir.H, doneDir.Mtime);
                    NtClose(doneDir.H);
                    stack.RemoveAt(stack.Count - 1);
                }
                Stopwatch hb = Stopwatch.StartNew();
                long lastHbMs = 0;
                long placedBytes = 0;
                PlaceResumable(S, D, "", replace, v2, 0, hb, ref lastHbMs, ref placedBytes);
                Empty(S, 0);
                Unlink(S);
                NtClose(S); S = IntPtr.Zero;
                NtClose(D); D = IntPtr.Zero;
                foreach (string c in conflicts) Rec("C", c);
                foreach (string e in errors) Rec("E", e);
                Put("Z");
                return 0;
            }
            catch
            {
                if (activeFile != IntPtr.Zero)
                {
                    if (!explicitCancel) { try { FlushFileBuffers(activeFile); } catch { } }
                    try { NtClose(activeFile); } catch { }
                }
                for (int i = stack.Count - 1; i >= 1; i--)
                {
                    if (stack[i].H != IntPtr.Zero) { try { NtClose(stack[i].H); } catch { } }
                }
                if (((explicitCancel && stageReady) || (createdStage && !stageReady)) && S != IntPtr.Zero)
                {
                    try { Empty(S, 0); Unlink(S); } catch { }
                }
                if (S != IntPtr.Zero) { try { NtClose(S); } catch { } }
                if (D != IntPtr.Zero) { try { NtClose(D); } catch { } }
                throw;
            }
        }

        static int CmdRecv()
        {
            string dst = Field(); tag = Field(); string modeRaw = Field();
            if (!System.Text.RegularExpressions.Regex.IsMatch(tag, "^\\.tailfiles-incoming-[0-9a-f]{16}$")) throw new Stop("bad tag", 2);
            int colon = modeRaw.IndexOf(':');
            string baseMode = colon < 0 ? modeRaw : modeRaw.Substring(0, colon);
            string optsRaw = colon < 0 ? "" : modeRaw.Substring(colon + 1);
            if (baseMode != "keep" && baseMode != "replace") throw new Stop("bad mode", 2);
            bool replace = baseMode == "replace";
            bool v2 = false, v2Ack = false, resumable = false;
            string txid = "";
            ParseRecvOpts(optsRaw, tag, ref v2, ref v2Ack, ref resumable, ref txid);
            if (resumable) return CmdRecvResumable(dst, replace, v2, v2Ack, txid);

            IntPtr D = Top(dst);
            List<Frame> stack = new List<Frame>();
            Frame top = new Frame(); top.Rel = ""; top.H = D;
            stack.Add(top);
            PendingV2File pendingFile = null;
            bool skippedFile = false;
            string skippedRel = null;
            try
            {
                while (true)
                {
                    int t = Byte();
                    if (t < 0) throw new Stop("short input", 2);
                    if (t == 'X') throw new Stop("cancelled", 3);
                    if (t == 'H')
                    {
                        string hex = Field().Trim();
                        if (!ValidSha256Hex(hex)) throw new Stop("bad checksum record", 2);
                        if (skippedFile)
                        {
                            string sRel = skippedRel;
                            skippedFile = false;
                            skippedRel = null;
                            if (v2Ack && sRel != null) EmitAck(sRel);
                            continue;
                        }
                        if (pendingFile == null || pendingFile.Verified) throw new Stop("unexpected checksum record", 2);
                        if (!string.Equals(hex, pendingFile.ShaHex, StringComparison.OrdinalIgnoreCase))
                        {
                            string badRel = pendingFile.Rel;
                            temps.Remove(pendingFile.H);
                            try { Unlink(pendingFile.H); } catch { }
                            try { NtClose(pendingFile.H); } catch { }
                            pendingFile = null;
                            EmitNack(v2, badRel, "sha256 mismatch");
                            throw new Stop("sha256 checksum mismatch for " + badRel, 11);
                        }
                        pendingFile.Verified = true;
                        PendingV2File toCommit = pendingFile;
                        pendingFile = null;
                        CommitPendingV2(toCommit, replace, v2Ack);
                        continue;
                    }
                    skippedFile = false;
                    skippedRel = null;
                    if (pendingFile != null)
                    {
                        PendingV2File toCommit = pendingFile;
                        pendingFile = null;
                        CommitPendingV2(toCommit, replace, v2Ack);
                    }
                    if (t == 'M')
                    {
                        string opt = Field().TrimEnd('\r', '\n');
                        bool rTmp = false;
                        ParseRecvOpts(opt, tag, ref v2, ref v2Ack, ref rTmp, ref txid);
                        if (rTmp) throw new Stop("resumable mode must be enabled in recv header", 2);
                        continue;
                    }
                    if (t == 'Z') break;
                    string p = Field();
                    int slash = p.LastIndexOf('/');
                    string par = slash < 0 ? "" : p.Substring(0, slash), name = p.Substring(slash + 1);
                    CheckName(name);
                    while (stack.Count > 1 && stack[stack.Count - 1].Rel != par) { Finish(stack[stack.Count - 1], replace); stack.RemoveAt(stack.Count - 1); }
                    Frame P = stack[stack.Count - 1];
                    if (P.Rel != par) throw new Stop("out of order: " + p, 2);
                    if (t == 'D')
                    {
                        long mode = Number(), mt = Number();
                        if (stack.Count > MAX_DEPTH) throw new Stop(p + " has folders nested more than 512 deep", 2);
                        Frame f = new Frame(); f.Rel = p; f.Mtime = mt;
                        if (P.Skip) { f.Skip = true; }
                        else if (P.New)
                        {
                            int st = Open(P.H, name, GENERIC_READ | GENERIC_WRITE | DELETE, CREATE, DIRECTORY_FILE, true, out f.H);
                            if (st == NAME_COLLISION) throw new Stop(CaseClash(p), 1);
                            if (st < 0) throw new Stop("Can't create " + p + " (" + Why(st) + ")", 1);
                            f.New = true;
                        }
                        else
                        {
                            IntPtr e;
                            int st = Open(P.H, name, GENERIC_READ, OPEN, 0, true, out e);
                            if (st >= 0)
                            {
                                Info i = Examine(e);
                                if (replace && i.Dir && !i.Link) { f.H = e; }  // merge into this real folder, held
                                else { NtClose(e); conflicts.Add(p); f.Skip = true; }
                            }
                            else
                            {
                                st = Open(P.H, TempName(), GENERIC_READ | GENERIC_WRITE | DELETE, CREATE, DIRECTORY_FILE, true, out f.H);
                                if (st < 0) throw new Stop("Can't write to " + (par == "" ? dst : par) + " (" + Why(st) + ")", 1);
                                f.New = true; f.Temp = true; f.Parent = P.H; f.Final = name;
                                temps.Add(f.H);
                            }
                        }
                        stack.Add(f);
                    }
                    else if (t == 'F')
                    {
                        long mode = Number(), mt = Number(), size = Number();
                        if (P.Skip) { Drain(size); skippedFile = true; skippedRel = p; continue; }
                        IntPtr h;
                        bool temp = !P.New;
                        int st = Open(P.H, temp ? TempName() : name, GENERIC_WRITE | GENERIC_READ | DELETE, CREATE, NON_DIRECTORY_FILE, true, out h);
                        if (st == NAME_COLLISION && !temp) throw new Stop(CaseClash(p), 1);
                        if (st < 0) throw new Stop("Can't create " + p + " (" + Why(st) + ")", 1);
                        if (temp) temps.Add(h);
                        if (v2)
                        {
                            try
                            {
                                string shaHex;
                                using (SHA256 sha = SHA256.Create())
                                {
                                    shaHex = WriteDataHashed(h, size, p, sha);
                                }
                                SetTime(h, mt);
                                PendingV2File pf = new PendingV2File();
                                pf.H = h; pf.ParentDir = P.H; pf.Name = name; pf.Rel = p;
                                pf.Temp = temp; pf.ShaHex = shaHex; pf.Size = size;
                                pendingFile = pf;
                            }
                            catch
                            {
                                if (temps.Remove(h)) { try { Unlink(h); } catch { } }
                                try { NtClose(h); } catch { }
                                throw;
                            }
                        }
                        else
                        {
                            try
                            {
                                WriteData(h, size, p);
                                SetTime(h, mt);
                                if (temp)
                                {
                                    st = RenameTo(h, P.H, replace ? RealName(P.H, name) : name, replace);
                                    if (st < 0) { (st == NAME_COLLISION || replace ? conflicts : errors).Add(p); Unlink(h); }
                                    temps.Remove(h);
                                }
                            }
                            catch
                            {
                                // Cut off partway: remove the unfinished file through
                                // this handle while it is still open.
                                if (temps.Remove(h)) { try { Unlink(h); } catch { } }
                                throw;
                            }
                            finally { NtClose(h); }
                        }
                    }
                    else throw new Stop("bad record", 2);
                }
                Stopwatch hb = Stopwatch.StartNew();
                long lastHbMs = 0;
                while (stack.Count > 0)
                {
                    MaybeHeartbeat(v2, hb, ref lastHbMs, 0);
                    Finish(stack[stack.Count - 1], replace);
                    stack.RemoveAt(stack.Count - 1);
                }
            }
            catch
            {
                if (pendingFile != null)
                {
                    if (temps.Remove(pendingFile.H)) { try { Unlink(pendingFile.H); } catch { } }
                    try { NtClose(pendingFile.H); } catch { }
                    pendingFile = null;
                }
                // Close non-temp descendant dir handles innermost-first so
                // emptying and unlinking parent temp dirs succeeds cleanly.
                for (int i = stack.Count - 1; i >= 1; i--)
                {
                    if (!stack[i].Skip && !stack[i].Temp && stack[i].H != IntPtr.Zero)
                    {
                        try { NtClose(stack[i].H); } catch { }
                    }
                }
                // Remove this copy's unfinished items, through their handles.
                for (int i = temps.Count - 1; i >= 0; i--)
                {
                    IntPtr h = temps[i];
                    try { if (Examine(h).Dir) Empty(h, 0); Unlink(h); } catch { }
                    try { NtClose(h); } catch { }
                }
                try { NtClose(D); } catch { }
                throw;
            }
            NtClose(D);
            foreach (string c in conflicts) Rec("C", c);
            foreach (string e in errors) Rec("E", e);
            Put("Z");
            return 0;
        }

        // ------------------------------------------------------------ space
        static int CmdSpace()
        {
            string dir = Field();
            string norm = NormalizeDrivePath(dir);
            IntPtr D = Top(dir);
            NtClose(D);
            ulong avail = 0, total = 0, free = 0;
            if (!GetDiskFreeSpaceExW(ExtendedWinPath(norm), out avail, out total, out free))
            {
                DriveInfo di = new DriveInfo(norm.Substring(0, 1));
                avail = (ulong)Math.Max(0L, di.AvailableFreeSpace);
                total = (ulong)Math.Max(0L, di.TotalSize);
            }
            Put(avail.ToString() + "\0" + total.ToString() + "\0");
            return 0;
        }

        // ----------------------------------------------------------- rename
        static int CmdRename()
        {
            string dir = Field(), old = Field(), neu = Field();
            IntPtr D = Top(dir), h;
            int st = Open(D, old, DELETE | READ_ATTRIBUTES, OPEN, 0, true, out h);
            if (st < 0) throw new Stop(old + ": " + Why(st), st == NOT_FOUND ? 4 : 1);
            st = RenameTo(h, D, neu, false);
            NtClose(h);
            if (st == NAME_COLLISION) throw new Stop("exists", 17);
            if (st < 0) throw new Stop(Why(st), 1);
            return 0;
        }

        // ----------------------------------------------------------- exists
        static int CmdExists()
        {
            string dir = Field(); long count = Number();
            IntPtr D = Top(dir);
            for (long k = 0; k < count; k++)
            {
                string n = Field(); IntPtr h;
                int st = Open(D, n, READ_ATTRIBUTES, OPEN, 0, true, out h);
                if (st >= 0) NtClose(h);
                Put(st >= 0 ? "1" : "0");
            }
            return 0;
        }

        // ----------------------------------------------------------- delete
        // Every path is checked before anything is deleted: not a drive, not
        // the profile folder or anything containing it, as written and as
        // the opened item really is (junctions in its parents resolved).
        static string Norm(string p) { return p.TrimEnd('\\').ToLowerInvariant(); }

        static string FinalPath(IntPtr h, string label, int errCode)
        {
            StringBuilder sb = new StringBuilder(32768);
            uint n = GetFinalPathNameByHandleW(h, sb, 32768, 0);
            if (n == 0 || n >= 32768) throw new Stop("Can't resolve " + label, errCode);
            string real = sb.ToString();
            if (real.StartsWith("\\\\?\\UNC\\", StringComparison.Ordinal)) real = "\\\\" + real.Substring(8);
            else if (real.StartsWith("\\\\?\\", StringComparison.Ordinal)) real = real.Substring(4);
            return real;
        }

        static bool ProtectsHome(string candidate, string home, string realHome)
        {
            string c = Norm(candidate);
            if (c.Length < 4) return true;
            string prefix = c + "\\";
            return (home + "\\").StartsWith(prefix, StringComparison.Ordinal)
                || (realHome + "\\").StartsWith(prefix, StringComparison.Ordinal);
        }

        static int CmdDelete()
        {
            string rawHome = Environment.GetEnvironmentVariable("USERPROFILE") ?? "";
            if (rawHome.Length < 4) throw new Stop("cannot resolve the home folder", 3);
            string home;
            try { home = Norm(NormalizeDrivePath(rawHome)); }
            catch (Stop) { throw new Stop("cannot resolve the home folder", 3); }
            if (home.Length < 4) throw new Stop("cannot resolve the home folder", 3);
            string realHome = "";
            Info homeInfo = null;
            IntPtr homeHandle = IntPtr.Zero;
            try
            {
                homeHandle = Top(rawHome);
                homeInfo = Examine(homeHandle);
                realHome = Norm(FinalPath(homeHandle, "the home folder", 3));
            }
            catch (Stop) { throw new Stop("cannot resolve the home folder", 3); }
            finally { if (homeHandle != IntPtr.Zero) NtClose(homeHandle); }
            if (realHome.Length < 4) throw new Stop("cannot resolve the home folder", 3);
            long count = Number();
            List<IntPtr[]> items = new List<IntPtr[]>();
            try
            {
                for (long k = 0; k < count; k++)
                {
                    string full = NormalizeDrivePath(Field()).TrimEnd('\\');
                    if (ProtectsHome(full, home, realHome))
                        throw new Stop("Refusing to delete " + full, 5);
                    string parent, leaf;
                    SplitDriveParentLeaf(full, out parent, out leaf);
                    IntPtr P = Top(parent), h;
                    int st = Open(P, leaf, DELETE | GENERIC_READ, OPEN, 0, true, out h);
                    if (st < 0) { NtClose(P); throw new Stop("Can't delete " + full + ": " + Why(st), 1); }
                    items.Add(new IntPtr[] { P, h });
                    string real = FinalPath(h, full, 1);
                    Info targetInfo = Examine(h);
                    if (Same(targetInfo, homeInfo) || ProtectsHome(real, home, realHome))
                        throw new Stop("Refusing to delete " + full + " (it is " + real + ")", 5);
                }
                foreach (IntPtr[] it in items)
                {
                    Info i = Examine(it[1]);
                    if (i.Dir && !i.Link) Empty(it[1], 0);
                    int st = Unlink(it[1]);
                    if (st < 0) throw new Stop("Can't delete: " + Why(st), 1);
                }
            }
            finally { foreach (IntPtr[] it in items) { NtClose(it[1]); NtClose(it[0]); } }
            return 0;
        }

        // ------------------------------------------------------------- main
        public static int Main(string[] args)
        {
            return Run(new Pipe(-10));
        }

        public static int Run(Stream stdin)
        {
            input = stdin;
            output = new BufferedStream(new Pipe(-11), 262144);
            try
            {
                string cmd = Field();
                int rc;
                if (cmd == "send") rc = CmdSend();
                else if (cmd == "recv") rc = CmdRecv();
                else if (cmd == "rename") rc = CmdRename();
                else if (cmd == "exists") rc = CmdExists();
                else if (cmd == "delete") rc = CmdDelete();
                else if (cmd == "space") rc = CmdSpace();
                else throw new Stop("unknown command", 2);
                output.Flush();
                return rc;
            }
            catch (Stop e) { try { output.Flush(); } catch { } Err(e.Message); return e.Code; }
            catch (Exception e) { try { output.Flush(); } catch { } Err(e.Message); return 1; }
        }

        static void Err(string m)
        {
            byte[] b = Encoding.UTF8.GetBytes(m + "\n");
            try { new Pipe(-12).Write(b, 0, b.Length); } catch { }
        }
    }
}
