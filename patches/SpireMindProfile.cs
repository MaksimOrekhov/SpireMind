using System.Diagnostics;
using System.Text.Json;

namespace SpireMentor;

// Compiled into the diagnostic DLL only. Control files and results live outside the game.
internal static class SpireMindProfile
{
    private static readonly string DirectoryPath = Path.Combine(Path.GetTempPath(), "SpireMind-profile");
    private static readonly string ControlPath = Path.Combine(DirectoryPath, "request.txt");
    private static int _thread;
    private static long _nextPoll;
    private static string _request = "";
    private static string _mode = "full";
    private static Window? _window;

    internal static bool Hidden => _mode == "hidden";
    internal static bool Panel => _mode is "full" or "panel";
    internal static bool Highlights => _mode is "full" or "highlights";

    internal static bool Tick(long? state, bool connected)
    {
        _thread = Environment.CurrentManagedThreadId;
        long now = Stopwatch.GetTimestamp();
        if (_window is { } window)
        {
            if (!window.Begun && now >= window.Start)
                window.Begin(state, connected);
            else if (window.Begun)
            {
                window.StateChanges += window.LastState != state || window.LastConnection != connected ? 1 : 0;
                window.LastState = state;
                window.LastConnection = connected;
                if (now >= window.End)
                {
                    _window = null;
                    window.Save(now);
                }
            }
        }
        if (now < _nextPoll)
            return false;
        _nextPoll = now + Stopwatch.Frequency / 2;
        try
        {
            if (!File.Exists(ControlPath))
                return false;
            string request = File.ReadAllText(ControlPath).Trim();
            if (request == _request)
                return false;
            string[] fields = request.Split(' ', StringSplitOptions.RemoveEmptyEntries);
            if (fields.Length != 3 || !Guid.TryParseExact(fields[0], "N", out _) ||
                fields[1] is not ("hidden" or "panel" or "highlights" or "full") ||
                !int.TryParse(fields[2], out int seconds) || seconds is < 10 or > 60)
                return false;
            _request = request;
            _mode = fields[1];
            _window = new Window(fields[0], _mode, now + 2 * Stopwatch.Frequency, seconds);
            return true;
        }
        catch (IOException)
        {
            return false;
        }
    }

    internal static void Frame()
    {
        if (_window is not { Begun: true } window)
            return;
        long now = Stopwatch.GetTimestamp();
        if (window.LastFrame != 0)
            window.Intervals.Add(now - window.LastFrame);
        window.LastFrame = now;
    }

    internal static Scope Measure(string name) =>
        _window is { Begun: true } window && _thread == Environment.CurrentManagedThreadId
            ? new Scope(window, name)
            : default;

    internal readonly struct Scope(Window window, string name) : IDisposable
    {
        private readonly long _started = Stopwatch.GetTimestamp();
        private readonly long _allocated = GC.GetAllocatedBytesForCurrentThread();

        public void Dispose()
        {
            if (window != null)
                window.Record(name, Stopwatch.GetTimestamp() - _started,
                    GC.GetAllocatedBytesForCurrentThread() - _allocated);
        }
    }

    private sealed class Cost
    {
        internal int Calls;
        internal long Bytes;
        internal readonly List<long> Durations = new(16384);
    }

    internal sealed class Window(string id, string mode, long start, int seconds)
    {
        internal long Start => start;
        internal long End => start + seconds * Stopwatch.Frequency;
        internal bool Begun;
        internal long LastFrame;
        internal long? LastState;
        internal bool LastConnection;
        internal int StateChanges;
        internal readonly List<long> Intervals = new(32768);
        private readonly Dictionary<string, Cost> _costs = new(StringComparer.Ordinal);
        private long _managedBytes;
        private long _mainBytes;
        private TimeSpan _cpu;
        private readonly int[] _collections = new int[3];
        private long? _initialState;
        private bool _initialConnection;

        internal void Begin(long? state, bool connected)
        {
            using var process = Process.GetCurrentProcess();
            _cpu = process.TotalProcessorTime;
            _initialState = LastState = state;
            _initialConnection = LastConnection = connected;
            for (int i = 0; i < _collections.Length; i++)
                _collections[i] = GC.CollectionCount(i);
            _managedBytes = GC.GetTotalAllocatedBytes();
            _mainBytes = GC.GetAllocatedBytesForCurrentThread();
            Begun = true;
        }

        internal void Record(string name, long ticks, long bytes)
        {
            if (!_costs.TryGetValue(name, out Cost? cost))
                _costs.Add(name, cost = new Cost());
            cost.Calls++;
            cost.Bytes += bytes;
            cost.Durations.Add(ticks);
        }

        private static double Ms(double ticks) => ticks * 1000 / Stopwatch.Frequency;

        private static object Distribution(List<long> values)
        {
            values.Sort();
            double? At(double percentile) => values.Count > 0
                ? Ms(values[(int)Math.Ceiling(values.Count * percentile) - 1])
                : null;
            return new { p50 = At(.50), p95 = At(.95), p99 = At(.99), max = At(1) };
        }

        internal void Save(long now)
        {
            using var process = Process.GetCurrentProcess();
            double elapsed = Ms(now - start);
            var bytes = new
            {
                main = GC.GetAllocatedBytesForCurrentThread() - _mainBytes,
                managed = GC.GetTotalAllocatedBytes() - _managedBytes,
            };
            var result = new
            {
                mode,
                elapsed_ms = elapsed,
                initial_state = _initialState,
                initial_connected = _initialConnection,
                state_changes = StateChanges,
                frames = Intervals.Count,
                fps = Intervals.Count > 0 ? 1000 / Ms(Intervals.Average()) : (double?)null,
                frame_ms = Distribution(Intervals),
                game_cpu_percent_one_core = (process.TotalProcessorTime - _cpu).TotalMilliseconds * 100 / elapsed,
                allocated_bytes = bytes,
                gc = _collections.Select((count, gen) => GC.CollectionCount(gen) - count).ToArray(),
                inclusive_main_thread_costs = _costs.ToDictionary(
                    entry => entry.Key,
                    entry => new
                    {
                        calls = entry.Value.Calls,
                        bytes = entry.Value.Bytes,
                        total_ms = entry.Value.Durations.Sum(ticks => Ms(ticks)),
                        ms = Distribution(entry.Value.Durations),
                    }),
            };
            File.WriteAllText(Path.Combine(DirectoryPath, id + ".json"), JsonSerializer.Serialize(result));
        }
    }
}
