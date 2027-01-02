// H5's durable, closed-loop YCSB A/B/C driver. The generator and histogram
// follow emberkv-bench/src/{workload,lib,hist}.rs.
#include <algorithm>
#include <array>
#include <charconv>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <iomanip>
#include <iostream>
#include <limits>
#include <map>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>

#ifndef H5_SELFTEST_ONLY
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <exception>
#include <filesystem>
#include <fstream>
#include <memory>
#include <mutex>
#include <sstream>
#include <sys/resource.h>
#include <thread>
#include <vector>

#include <rocksdb/c.h>
#endif

namespace {

using U64 = std::uint64_t;
constexpr U64 default_seed = 0x00E4BE125EED;
constexpr U64 warmup_seed_salt = 0x5741524D55505345;
constexpr U64 mib = U64{1} << 20;
constexpr U64 gib = U64{1} << 30;

struct Rng {
    U64 state;

    U64 next() {
        U64 z = (state += 0x9E3779B97F4A7C15);
        z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9;
        z = (z ^ (z >> 27)) * 0x94D049BB133111EB;
        return z ^ (z >> 31);
    }

    static Rng stream(U64 seed, U64 n) {
        const U64 base = Rng{seed}.next();
        return Rng{Rng{base ^ n}.next()};
    }

    double unit() { return static_cast<double>(next() >> 11) / (U64{1} << 53); }

    U64 below(U64 n) {
        // High 64 bits of the 128-bit product, using standard C++17.
        const U64 value = next();
        constexpr U64 low_mask = 0xffffffff;
        const U64 low = (value & low_mask) * (n & low_mask);
        const U64 cross = (value >> 32) * (n & low_mask) + (low >> 32);
        const U64 carry = (value & low_mask) * (n >> 32) + (cross & low_mask);
        return (value >> 32) * (n >> 32) + (cross >> 32) + (carry >> 32);
    }
};

int log2_floor(U64 value) {
    int bits = 0;
    for (int shift : {32, 16, 8, 4, 2, 1}) {
        if (value >> shift) {
            value >>= shift;
            bits += shift;
        }
    }
    return bits;
}

class Scramble {
public:
    explicit Scramble(U64 n) : n_(n), half_bits_(n > 1 ? (log2_floor(n - 1) + 2) / 2 : 1) {}

    U64 key_of(U64 rank) const {
        const U64 mask = (U64{1} << half_bits_) - 1;
        U64 x = rank;
        do {
            U64 left = x >> half_bits_;
            U64 right = x & mask;
            for (U64 round = 0; round < 4; ++round) {
                const U64 mixed = Rng{right ^ (round << 56)}.next() & mask;
                const U64 next = left ^ mixed;
                left = right;
                right = next;
            }
            x = (left << half_bits_) | right;
        } while (x >= n_);
        return x;
    }

private:
    U64 n_;
    int half_bits_;
};

double log1p_over(double x) {
    if (std::abs(x) > 1e-8) {
        return std::log1p(x) / x;
    }
    return 1.0 - x * (0.5 - x * (1.0 / 3.0 - 0.25 * x));
}

double expm1_over(double x) {
    if (std::abs(x) > 1e-8) {
        return std::expm1(x) / x;
    }
    return 1.0 + x * 0.5 * (1.0 + x * (1.0 / 3.0) * (1.0 + 0.25 * x));
}

class Zipf {
public:
    Zipf(U64 n, double theta) : n_(n), theta_(theta) {
        if (theta != 0 && n > 1) {
            skew_.emplace(Skew{integral(1.5) - 1.0,
                               integral(static_cast<double>(n) + 0.5),
                               2.0 - inverse(integral(2.5) - weight(2.0)),
                               Scramble(n)});
        }
    }

    U64 sample(Rng& rng) const {
        if (!skew_) {
            return rng.below(n_);
        }
        for (;;) {
            const double u = skew_->last + rng.unit() * (skew_->first - skew_->last);
            const double x = inverse(u);
            if (!std::isfinite(x) || x > static_cast<double>(n_) + 1.0) {
                continue;
            }
            // Rust's floating-to-u64 cast saturates even at the rounded 2^64.
            const double rounded = x + 0.5;
            const U64 k = rounded >= 0x1p64 ? n_ : std::clamp(static_cast<U64>(rounded), U64{1}, n_);
            const double kf = static_cast<double>(k);
            if (kf - x <= skew_->near || u >= integral(kf + 0.5) - weight(kf)) {
                return k - 1;
            }
        }
    }

    U64 sample_key(Rng& rng) const { return key_of_sample(sample(rng)); }

    U64 key_of_sample(U64 rank) const { return skew_ ? skew_->scramble.key_of(rank) : rank; }

private:
    struct Skew {
        double first;
        double last;
        double near;
        Scramble scramble;
    };

    double weight(double x) const { return std::exp(-theta_ * std::log(x)); }

    double integral(double x) const {
        const double ln = std::log(x);
        return expm1_over((1.0 - theta_) * ln) * ln;
    }

    double inverse(double x) const {
        const double t = std::max(x * (1.0 - theta_), -1.0);
        return std::exp(log1p_over(t) * x);
    }

    U64 n_;
    double theta_;
    std::optional<Skew> skew_;
};

int get_pct(char workload) {
    switch (workload) {
        case 'A': return 50;
        case 'B': return 95;
        case 'C': return 100;
    }
    throw std::runtime_error("--workload must be A, B or C");
}

struct Operation {
    bool get;
    U64 id;
};

Operation next_operation(Rng& rng, const Zipf& zipf, int reads) {
    // A 100% durable class and TTL 0 consume no draws. Workload C still
    // consumes the operation choice before drawing its key.
    const bool get = rng.below(100) < static_cast<U64>(reads);
    return {get, zipf.sample_key(rng)};
}

std::string key_for(U64 id, std::size_t size) {
    std::string key(size, '0');
    for (auto byte = key.rbegin(); byte != key.rend() && id != 0; ++byte) {
        *byte = static_cast<char>('0' + id % 10);
        id /= 10;
    }
    return key;
}

unsigned char value_byte(U64 base, U64 offset) {
    return static_cast<unsigned char>((base + offset) % 251);
}

std::string value_for(U64 id, std::size_t size) {
    std::string value(size, '\0');
    const U64 base = id * 31;
    for (std::size_t i = 0; i < size; ++i) {
        reinterpret_cast<unsigned char&>(value[i]) = value_byte(base, i);
    }
    return value;
}

U64 value_hash(std::string_view value) {
    U64 hash = 14695981039346656037ULL;  // FNV-1a, for the self-test output.
    for (unsigned char byte : value) {
        hash = (hash ^ byte) * 1099511628211ULL;
    }
    return hash;
}

class Flags {
public:
    Flags(int argc, char** argv) {
        for (int i = 2; i < argc; i += 2) {
            const std::string name = argv[i];
            if (name.rfind("--", 0) != 0 || i + 1 == argc || !values_.emplace(name, argv[i + 1]).second) {
                throw std::runtime_error("expected one value for " + name);
            }
        }
    }

    std::string take(const std::string& name, std::string fallback = "") {
        auto entry = values_.extract(name);
        return entry.empty() ? fallback : entry.mapped();
    }

    U64 integer(const std::string& name, U64 fallback, U64 min = 0,
                U64 max = std::numeric_limits<U64>::max()) {
        const std::string value = take(name, std::to_string(fallback));
        U64 result = 0;
        const auto parsed = std::from_chars(value.data(), value.data() + value.size(), result);
        if (parsed.ec != std::errc{} || parsed.ptr != value.data() + value.size() ||
            result < min || result > max) {
            throw std::runtime_error("invalid " + name + ": " + value);
        }
        return result;
    }

    double real(const std::string& name, double fallback, double min, double max) {
        const std::string value = take(name);
        if (value.empty()) {
            return fallback;
        }
        std::size_t parsed = 0;
        const double result = std::stod(value, &parsed);
        if (parsed != value.size() || !std::isfinite(result) || result < min || result > max) {
            throw std::runtime_error("invalid " + name + ": " + value);
        }
        return result;
    }

    void finish() const {
        if (!values_.empty()) {
            throw std::runtime_error("unknown flag " + values_.begin()->first);
        }
    }

private:
    std::map<std::string, std::string> values_;
};

struct Workload {
    U64 keys;
    std::size_t key_size;
    std::size_t value_size;
    U64 seed;
    double theta;

    explicit Workload(Flags& flags, U64 default_keys = 0)
        : keys(flags.integer("--keys", default_keys, 1)),
          key_size(flags.integer("--key-size", 16, 1, 255)),
          value_size(flags.integer("--value-size", 16, 0, 8192)),
          seed(flags.integer("--seed", default_seed)),
          theta(flags.real("--zipf", 0.99, 0, std::numeric_limits<double>::max())) {
        if (std::to_string(keys - 1).size() > key_size) {
            throw std::runtime_error("--key-size cannot hold all key IDs");
        }
    }
};

void selftest(Flags& flags) {
    const Workload spec(flags, 1009);
    const U64 stream = flags.integer("--stream", 0);
    const U64 draws = flags.integer("--draws", 8, 1);
    const U64 id = flags.integer("--key-id", spec.keys - 1);
    const std::string window = flags.take("--window");
    U64 seed = spec.seed;
    if (!window.empty()) {
        U64 index = 0;
        const auto parsed = std::from_chars(window.data(), window.data() + window.size(), index);
        if (parsed.ec != std::errc{} || parsed.ptr != window.data() + window.size()) {
            throw std::runtime_error("invalid --window: " + window);
        }
        seed = Rng::stream(seed ^ warmup_seed_salt, index).state;
    }
    flags.finish();

    const Zipf zipf(spec.keys, spec.theta);
    const Scramble scramble(spec.keys);
    Rng raw{spec.seed};
    auto stream_draw = Rng::stream(seed, stream);
    auto rank_draw = stream_draw;
    auto a = stream_draw;
    auto b = stream_draw;
    auto c = stream_draw;
    std::cout << "raw stream rank key permutation A B C\n";
    for (U64 i = 0; i < draws; ++i) {
        const U64 rank = zipf.sample(rank_draw);
        std::cout << raw.next() << ' ' << stream_draw.next() << ' ' << rank << ' '
                  << zipf.key_of_sample(rank) << ' ' << scramble.key_of(i % spec.keys);
        for (const auto op : {next_operation(a, zipf, get_pct('A')),
                              next_operation(b, zipf, get_pct('B')),
                              next_operation(c, zipf, get_pct('C'))}) {
            std::cout << ' ' << (op.get ? 'R' : 'W') << ':' << op.id;
        }
        std::cout << '\n';
    }
    std::cout << "key=" << key_for(id, spec.key_size) << '\n'
              << "value_fnv1a64=" << std::hex << std::setfill('0') << std::setw(16)
              << value_hash(value_for(id, spec.value_size)) << std::dec << '\n';
}

#ifndef H5_SELFTEST_ONLY

using Clock = std::chrono::steady_clock;
using Seconds = std::chrono::duration<double>;
namespace fs = std::filesystem;

int default_background_jobs() {
    const unsigned cores = std::thread::hardware_concurrency();
    return static_cast<int>(std::max<unsigned>(2, cores));
}

int default_subcompactions(int jobs) { return std::max(1, std::min(4, jobs / 2)); }

struct Config {
    Workload workload;
    fs::path dir;
    U64 ram_budget;
    std::size_t write_buffer_size;
    int max_write_buffer_number;
    std::size_t cache_size;
    int max_background_jobs;
    std::uint32_t max_subcompactions;
    std::size_t block_size;
    double bloom_bits;
    bool pipelined;
    char profile = 'C';
    double seconds = 120;
    double fixed_warmup_seconds = 300;
    unsigned conns = 64;
    fs::path drive_stat;
    fs::path out_dir;
    U64 run_index = 1;

    Config(Flags& flags, bool load)
        : workload(flags), dir(flags.take("--dir")),
          ram_budget(flags.integer("--ram-budget", 8 * gib - 512 * mib, 1)),
          write_buffer_size(flags.integer("--write-buffer-size", 64 * mib, 1,
                                          std::numeric_limits<std::size_t>::max())),
          max_write_buffer_number(flags.integer("--max-write-buffer-number", 4, 2,
                                                std::numeric_limits<int>::max())),
          cache_size(cache_bytes(flags)),
          max_background_jobs(flags.integer("--max-background-jobs", default_background_jobs(), 2,
                                             std::numeric_limits<int>::max())),
          max_subcompactions(flags.integer("--max-subcompactions",
                                           default_subcompactions(max_background_jobs), 1,
                                           static_cast<U64>(max_background_jobs))),
          block_size(flags.integer("--block-size", 4096, 4096, 16384)),
          bloom_bits(flags.real("--bloom-bits", 10, 0, 100)),
          pipelined(flags.integer("--enable-pipelined-write", 1, 0, 1) != 0) {
        if (dir.empty()) {
            throw std::runtime_error("--dir is required");
        }
        if (block_size != 4096 && block_size != 8192 && block_size != 16384) {
            throw std::runtime_error("--block-size must be 4096, 8192 or 16384");
        }
        if (workload.keys > std::numeric_limits<U64>::max() / record_bytes()) {
            throw std::runtime_error("dataset byte count overflows u64");
        }
        if (!load) {
            const std::string name = flags.take("--workload");
            if (name.size() != 1) {
                throw std::runtime_error("--workload must be A, B or C");
            }
            profile = name[0] >= 'a' && name[0] <= 'c' ? name[0] - 'a' + 'A' : name[0];
            get_pct(profile);
            seconds = flags.real("--seconds", seconds, 1e-6, 86400);
            fixed_warmup_seconds = flags.real("--fixed-warmup-seconds", fixed_warmup_seconds, 1e-6, 86400);
            conns = flags.integer("--conns", conns, 1, 4096);
            drive_stat = flags.take("--drive-stat");
            out_dir = flags.take("--out-dir", ".");
            run_index = flags.integer("--run-index", 1, 1);
        }
        flags.finish();
    }

    U64 record_bytes() const { return workload.key_size + workload.value_size; }

private:
    std::size_t cache_bytes(Flags& flags) const {
        if ((ram_budget - 1) / max_write_buffer_number < write_buffer_size) {
            throw std::runtime_error("RAM budget must cover memtables and a nonempty cache");
        }
        const U64 available = ram_budget - static_cast<U64>(max_write_buffer_number) * write_buffer_size;
        return flags.integer("--cache-size", available, 1, std::min<U64>(
            available, std::numeric_limits<std::size_t>::max()));
    }
};

template <typename T, void (*Destroy)(T*)>
using Owned = std::unique_ptr<T, decltype(Destroy)>;

struct Free {
    void operator()(void* ptr) const { rocksdb_free(ptr); }
};

struct DbError {
    char* text = nullptr;

    ~DbError() { rocksdb_free(text); }

    void check(const std::string& what) const {
        if (text) {
            throw std::runtime_error(what + ": " + text);
        }
    }
};

class Store {
public:
    Store(const Config& cfg, bool load) {
        rocksdb_options_set_create_if_missing(options_.get(), load);
        rocksdb_options_set_error_if_exists(options_.get(), load);
        rocksdb_options_set_paranoid_checks(options_.get(), true);
        rocksdb_options_set_use_fsync(options_.get(), false);
        rocksdb_options_set_use_direct_reads(options_.get(), true);
        rocksdb_options_set_use_direct_io_for_flush_and_compaction(options_.get(), true);
        rocksdb_options_set_enable_pipelined_write(options_.get(), cfg.pipelined);
        rocksdb_options_set_compression(options_.get(), rocksdb_no_compression);
        rocksdb_options_set_write_buffer_size(options_.get(), cfg.write_buffer_size);
        rocksdb_options_set_max_write_buffer_number(options_.get(), cfg.max_write_buffer_number);
        rocksdb_options_set_max_background_jobs(options_.get(), cfg.max_background_jobs);
        rocksdb_options_set_max_subcompactions(options_.get(), cfg.max_subcompactions);
        rocksdb_options_enable_statistics(options_.get());
        rocksdb_options_set_statistics_level(options_.get(), rocksdb_statistics_level_except_histogram_or_timers);

        const Owned<rocksdb_cache_t, rocksdb_cache_destroy> cache(
            rocksdb_cache_create_lru(cfg.cache_size), rocksdb_cache_destroy);
        const Owned<rocksdb_block_based_table_options_t, rocksdb_block_based_options_destroy> table(
            rocksdb_block_based_options_create(), rocksdb_block_based_options_destroy);
        rocksdb_block_based_options_set_block_size(table.get(), cfg.block_size);
        rocksdb_block_based_options_set_block_cache(table.get(), cache.get());
        rocksdb_block_based_options_set_cache_index_and_filter_blocks(table.get(), true);
        if (cfg.bloom_bits > 0) {
            // The table options take ownership of the Bloom policy.
            rocksdb_block_based_options_set_filter_policy(
                table.get(), rocksdb_filterpolicy_create_bloom_full(cfg.bloom_bits));
        }
        rocksdb_options_set_block_based_table_factory(options_.get(), table.get());
        rocksdb_readoptions_set_verify_checksums(read_.get(), true);
        rocksdb_writeoptions_set_sync(write_.get(), true);

        DbError error;
        db_.reset(rocksdb_open(options_.get(), cfg.dir.c_str(), &error.text));
        error.check("open " + cfg.dir.string());
        if (!db_) {
            throw std::runtime_error("RocksDB open returned no DB");
        }
    }

    void verify(const std::string& key, U64 id, std::size_t expected_size) const {
        DbError error;
        const Owned<rocksdb_pinnable_handle_t, rocksdb_pinnable_handle_destroy> value(
            rocksdb_get_pinned_v2(db_.get(), read_.get(), key.data(), key.size(), &error.text),
            rocksdb_pinnable_handle_destroy);
        if (error.text) {
            error.check("GET " + key);
        }
        if (!value) {
            throw std::runtime_error("missing key " + key);
        }
        std::size_t size = 0;
        const char* data = rocksdb_pinnable_handle_get_value(value.get(), &size);
        if (size != expected_size) {
            throw std::runtime_error("wrong value size for " + key);
        }
        const U64 base = id * 31;
        for (std::size_t i = 0; i < size; ++i) {
            if (static_cast<unsigned char>(data[i]) != value_byte(base, i)) {
                throw std::runtime_error("wrong value bytes for " + key);
            }
        }
    }

    void put(const std::string& key, const std::string& value) const {
        DbError error;
        rocksdb_put(db_.get(), write_.get(), key.data(), key.size(), value.data(), value.size(), &error.text);
        if (error.text) {
            error.check("PUT " + key);
        }
    }

    void load(const Workload& workload) const {
        constexpr U64 batch_size = 512;  // emberkv-bench embedded prefill.
        const Owned<rocksdb_writebatch_t, rocksdb_writebatch_destroy> batch(
            rocksdb_writebatch_create(), rocksdb_writebatch_destroy);
        for (U64 first = 0; first < workload.keys;) {
            const U64 end = first + std::min(batch_size, workload.keys - first);
            for (U64 id = first; id < end; ++id) {
                const auto key = key_for(id, workload.key_size);
                const auto value = value_for(id, workload.value_size);
                rocksdb_writebatch_put(batch.get(), key.data(), key.size(), value.data(), value.size());
            }
            DbError error;
            rocksdb_write(db_.get(), write_.get(), batch.get(), &error.text);
            error.check("load batch starting at " + std::to_string(first));
            rocksdb_writebatch_clear(batch.get());
            first = end;
        }
    }

    void close(bool finish_load) {
        const Owned<rocksdb_wait_for_compact_options_t, rocksdb_wait_for_compact_options_destroy> wait(
            rocksdb_wait_for_compact_options_create(), rocksdb_wait_for_compact_options_destroy);
        rocksdb_wait_for_compact_options_set_abort_on_pause(wait.get(), true);
        rocksdb_wait_for_compact_options_set_close_db(wait.get(), true);
        rocksdb_wait_for_compact_options_set_flush(wait.get(), finish_load);
        DbError error;
        rocksdb_wait_for_compact(db_.get(), wait.get(), &error.text);
        error.check("finish RocksDB");
        db_.reset();
        check_background_errors();
    }

    struct Tickers {
        U64 wal;
        U64 flush;
        U64 compact;
        U64 stall_micros;
    };

    Tickers tickers() const {
        const std::unique_ptr<char, Free> text(rocksdb_options_statistics_get_string(options_.get()));
        if (!text) {
            throw std::runtime_error("RocksDB statistics unavailable");
        }
        std::istringstream stats(text.get());
        const std::array<std::string_view, 4> names{
            "rocksdb.wal.bytes COUNT : ",
            "rocksdb.flush.write.bytes COUNT : ",
            "rocksdb.compact.write.bytes COUNT : ",
            "rocksdb.stall.micros COUNT : ",
        };
        std::array<std::optional<U64>, 4> found;
        for (std::string line; std::getline(stats, line);) {
            for (std::size_t i = 0; i < names.size(); ++i) {
                if (line.compare(0, names[i].size(), names[i]) == 0) {
                    U64 value = 0;
                    const char* end = line.data() + line.size();
                    const auto parsed = std::from_chars(line.data() + names[i].size(), end, value);
                    if (parsed.ec != std::errc{} || parsed.ptr != end || found[i]) {
                        throw std::runtime_error("invalid RocksDB ticker: " + line);
                    }
                    found[i] = value;
                }
            }
        }
        if (!found[0] || !found[1] || !found[2] || !found[3]) {
            throw std::runtime_error("missing RocksDB write or stall ticker");
        }
        return {*found[0], *found[1], *found[2], *found[3]};
    }

    std::string write_stall_stats() const {
        std::ostringstream out;
        for (const char* prop : {"rocksdb.cf-write-stall-stats", "rocksdb.db-write-stall-stats"}) {
            const std::unique_ptr<char, Free> text(rocksdb_property_value(db_.get(), prop));
            out << '[' << prop << "]\n";
            if (text && *text) {
                out << text.get();
                if (text.get()[std::char_traits<char>::length(text.get()) - 1] != '\n') {
                    out << '\n';
                }
            }
        }
        return out.str();
    }

private:
    void check_background_errors() const {
        const std::unique_ptr<char, Free> text(rocksdb_options_statistics_get_string(options_.get()));
        constexpr std::string_view ticker = "rocksdb.error.handler.bg.error.count COUNT : 0\n";
        if (!text || std::string_view(text.get()).find(ticker) == std::string_view::npos) {
            throw std::runtime_error("RocksDB reported background errors or the ticker is missing");
        }
    }

    Owned<rocksdb_options_t, rocksdb_options_destroy> options_{
        rocksdb_options_create(), rocksdb_options_destroy};
    Owned<rocksdb_readoptions_t, rocksdb_readoptions_destroy> read_{
        rocksdb_readoptions_create(), rocksdb_readoptions_destroy};
    Owned<rocksdb_writeoptions_t, rocksdb_writeoptions_destroy> write_{
        rocksdb_writeoptions_create(), rocksdb_writeoptions_destroy};
    Owned<rocksdb_t, rocksdb_close> db_{nullptr, rocksdb_close};
};

class Histogram {
public:
    void record(U64 nanos) {
        over_max += nanos > max_ns;
        const U64 clamped = std::clamp(nanos, U64{1000}, max_ns);
        const int exponent = log2_floor(clamped);
        const U64 sub = (clamped - (U64{1} << exponent)) >> (exponent - 7);
        ++bins_[(exponent - 9) * 128 + sub];
        ++count;
    }

    void merge(const Histogram& other) {
        for (std::size_t i = 0; i < bins_.size(); ++i) {
            bins_[i] += other.bins_[i];
        }
        count += other.count;
        over_max += other.over_max;
    }

    std::string percentile(double pct) const {
        const auto rank = static_cast<U64>(std::ceil(pct / 100 * count));
        if (!rank || rank > count - over_max) {
            return "INCONCLUSIVE";
        }
        U64 seen = 0;
        for (std::size_t i = 0; i < bins_.size(); ++i) {
            seen += bins_[i];
            if (seen >= rank) {
                const U64 exp = 9 + i / 128;
                const U64 width = U64{1} << (exp - 7);
                const U64 mid = (U64{1} << exp) + (i % 128) * width + width / 2;
                std::ostringstream out;
                out << std::fixed << std::setprecision(1) << mid / 1000.0;
                return out.str();
            }
        }
        throw std::logic_error("histogram count disagrees with bins");
    }

    U64 count = 0;
    U64 over_max = 0;

private:
    static constexpr U64 max_ns = 100000000000ULL;
    std::array<U64, 28 * 128> bins_{};
};

constexpr double sample_seconds = 5;

struct Result {
    Histogram hist;
    U64 hits = 0;
    double elapsed = 0;
    std::vector<U64> window_ops;
    double rate() const { return hist.count / elapsed; }
};

Result run_window(const Store& store, const Config& cfg, const Zipf& zipf, U64 seed, double seconds) {
    const int reads = get_pct(cfg.profile);
    std::mutex mutex;
    std::condition_variable start;
    Clock::time_point begin;
    bool started = false;
    std::atomic<bool> stop{false};
    std::exception_ptr error;
    std::vector<Result> results(cfg.conns);
    const auto samples = static_cast<std::size_t>(std::ceil(seconds / sample_seconds));
    std::vector<std::thread> threads;
    threads.reserve(cfg.conns);
    const auto worker = [&](unsigned i) {
        try {
            auto rng = Rng::stream(seed, i);
            auto& result = results[i];
            result.window_ops.resize(samples);
            {
                std::unique_lock<std::mutex> lock(mutex);
                start.wait(lock, [&] { return started; });
            }
            auto last = Clock::now();
            while (!stop.load(std::memory_order_relaxed)) {
                const auto op = next_operation(rng, zipf, reads);
                const auto key = key_for(op.id, cfg.workload.key_size);
                if (op.get) {
                    store.verify(key, op.id, cfg.workload.value_size);
                    ++result.hits;
                } else {
                    store.put(key, value_for(op.id, cfg.workload.value_size));
                }
                const auto now = Clock::now();
                result.hist.record(std::chrono::duration_cast<std::chrono::nanoseconds>(now - last).count());
                last = now;
                const double elapsed = Seconds(now - begin).count();
                if (elapsed >= seconds) {
                    break;
                }
                ++result.window_ops[static_cast<std::size_t>(elapsed / sample_seconds)];
            }
            result.elapsed = Seconds(last - begin).count();
        } catch (...) {
            stop.store(true, std::memory_order_relaxed);
            const std::lock_guard<std::mutex> lock(mutex);
            if (!error) {
                error = std::current_exception();
            }
        }
    };

    try {
        for (unsigned i = 0; i < cfg.conns; ++i) {
            threads.emplace_back(worker, i);
        }
    } catch (...) {
        const std::lock_guard<std::mutex> lock(mutex);
        stop.store(true, std::memory_order_relaxed);
        error = std::current_exception();
    }
    {
        const std::lock_guard<std::mutex> lock(mutex);
        begin = Clock::now();
        started = true;
    }
    start.notify_all();
    for (auto& thread : threads) {
        thread.join();
    }
    if (error) {
        std::rethrow_exception(error);
    }

    Result total;
    total.window_ops.resize(samples);
    for (const auto& result : results) {
        total.hist.merge(result.hist);
        total.hits += result.hits;
        total.elapsed = std::max(total.elapsed, result.elapsed);
        for (std::size_t i = 0; i < samples; ++i) {
            total.window_ops[i] += result.window_ops[i];
        }
    }
    if (!total.hist.count || total.elapsed <= 0) {
        throw std::runtime_error("window completed no operations");
    }
    return total;
}

void print_windows(const char* phase, const Result& result, double seconds) {
    const auto& counts = result.window_ops;
    std::cout << phase << "_windows=" << counts.size() << '\n';
    std::vector<double> rates;
    for (std::size_t i = 0; i < counts.size(); ++i) {
        rates.push_back(counts[i] / std::min(sample_seconds, seconds - i * sample_seconds));
        std::cout << std::fixed << std::setprecision(1)
                  << phase << "_window_" << i + 1 << "_ops_per_s=" << rates.back() << '\n';
    }
    const auto bounds = std::minmax_element(rates.begin(), rates.end());
    std::cout << phase << "_min_ops_per_s=" << *bounds.first << '\n'
              << phase << "_max_ops_per_s=" << *bounds.second << '\n';
}

U64 sectors_written(const fs::path& path) {
    if (path.empty()) {
        return 0;
    }
    std::ifstream in(path);
    std::string field;
    for (int i = 0; i < 7; ++i) {
        if (!(in >> field)) {
            throw std::runtime_error("cannot read field 7 of " + path.string());
        }
    }
    U64 sectors = 0;
    const auto parsed = std::from_chars(field.data(), field.data() + field.size(), sectors);
    if (parsed.ec != std::errc{} || parsed.ptr != field.data() + field.size()) {
        throw std::runtime_error("invalid written sectors in " + path.string());
    }
    return sectors;
}

U64 delta(U64 before, U64 after, U64 scale = 1) {
    if (after < before || after - before > std::numeric_limits<U64>::max() / scale) {
        throw std::runtime_error("invalid write counter delta");
    }
    return (after - before) * scale;
}

struct CpuTime {
    U64 user_us = 0;
    U64 sys_us = 0;

    U64 total_us() const { return user_us + sys_us; }

    CpuTime saturating_sub(const CpuTime& earlier) const {
        return {user_us >= earlier.user_us ? user_us - earlier.user_us : 0,
                sys_us >= earlier.sys_us ? sys_us - earlier.sys_us : 0};
    }
};

CpuTime process_cpu_time() {
    rusage ru{};
    if (getrusage(RUSAGE_SELF, &ru) != 0) {
        throw std::runtime_error("getrusage(RUSAGE_SELF) failed");
    }
    const auto to_us = [](const timeval& tv) -> U64 {
        if (tv.tv_sec < 0 || tv.tv_usec < 0) {
            return 0;
        }
        return static_cast<U64>(tv.tv_sec) * 1000000ULL + static_cast<U64>(tv.tv_usec);
    };
    return {to_us(ru.ru_utime), to_us(ru.ru_stime)};
}

std::string format_micros_as_s(U64 us) {
    std::ostringstream out;
    out << (us / 1000000ULL) << '.' << std::setw(6) << std::setfill('0') << (us % 1000000ULL);
    return out.str();
}

std::string format_ops_per_cpu_s(U64 ops, U64 total_us) {
    if (total_us == 0) {
        return "na";
    }
    std::ostringstream out;
    out << std::fixed << std::setprecision(0)
        << (static_cast<double>(ops) / (static_cast<double>(total_us) / 1e6));
    return out.str();
}

std::string json_number(double value) {
    std::array<char, 32> buffer{};
    const auto converted = std::to_chars(buffer.data(), buffer.data() + buffer.size(), value);
    if (converted.ec != std::errc{}) {
        throw std::runtime_error("cannot render configuration number");
    }
    return std::string(buffer.data(), converted.ptr);
}

void write_config(const Config& cfg) {
    const auto& work = cfg.workload;
    const auto path = cfg.out_dir / ("run-" + std::to_string(cfg.run_index) + "-h5-config.json");
    std::ofstream out(path);
    out << "{\n"
        << "  \"workload\": \"" << cfg.profile << "\",\n"
        << "  \"transport\": \"embedded\",\n"
        << "  \"durability\": \"fsync-before-ack\",\n"
        << "  \"zipf\": " << json_number(work.theta) << ",\n"
        << "  \"mode\": \"closed\",\n"
        << "  \"durable_pct\": 100,\n"
        << "  \"ttl\": 0,\n"
        << "  \"get_pct\": " << get_pct(cfg.profile) << ",\n"
        << "  \"key_size\": " << work.key_size << ",\n"
        << "  \"value_size\": " << work.value_size << ",\n"
        << "  \"keys\": " << work.keys << ",\n"
        << "  \"record_bytes\": " << cfg.record_bytes() << ",\n"
        << "  \"data_bytes\": " << work.keys * cfg.record_bytes() << ",\n"
        << "  \"seed\": " << work.seed << ",\n"
        << "  \"conns\": " << cfg.conns << ",\n"
        << "  \"seconds\": " << json_number(cfg.seconds) << ",\n"
        << "  \"fixed_warmup_seconds\": " << json_number(cfg.fixed_warmup_seconds) << ",\n"
        << "  \"sample_seconds\": " << sample_seconds << ",\n"
        << "  \"sync\": true,\n"
        << "  \"use_fsync\": false,\n"
        << "  \"use_direct_reads\": true,\n"
        << "  \"use_direct_io_for_flush_and_compaction\": true,\n"
        << "  \"compression\": \"none\",\n"
        << "  \"cache_index_and_filter_blocks\": true,\n"
        << "  \"ram_budget\": " << cfg.ram_budget << ",\n"
        << "  \"cache_size\": " << cfg.cache_size << ",\n"
        << "  \"write_buffer_size\": " << cfg.write_buffer_size << ",\n"
        << "  \"max_write_buffer_number\": " << cfg.max_write_buffer_number << ",\n"
        << "  \"max_background_jobs\": " << cfg.max_background_jobs << ",\n"
        << "  \"max_subcompactions\": " << cfg.max_subcompactions << ",\n"
        << "  \"block_size\": " << cfg.block_size << ",\n"
        << "  \"bloom_bits\": " << cfg.bloom_bits << ",\n"
        << "  \"enable_pipelined_write\": " << std::boolalpha << cfg.pipelined << ",\n"
        << "  \"shutdown_compaction_policy\": \"wait_and_count\"\n}\n";
    out.close();
    if (!out) {
        throw std::runtime_error("cannot write " + path.string());
    }
}

std::optional<U64> parse_stall_events(const std::string& text) {
    std::istringstream in(text);
    bool seen = false;
    U64 total = 0;
    for (std::string line; std::getline(in, line);) {
        const auto pos = line.find("Stalls(count):");
        if (pos != std::string::npos) {
            std::istringstream rest(line.substr(pos + 14));
            std::string token;
            while (rest >> token) {
                U64 count = 0;
                const auto parsed = std::from_chars(token.data(), token.data() + token.size(), count);
                if (parsed.ec == std::errc{} && parsed.ptr == token.data() + token.size()) {
                    total += count;
                    seen = true;
                }
            }
            continue;
        }
        for (const std::string_view key : {"total-stop:", "total-slowdown:"}) {
            if (line.compare(0, key.size(), key) == 0) {
                std::istringstream rest(line.substr(key.size()));
                U64 count = 0;
                if (rest >> count) {
                    total += count;
                    seen = true;
                }
            }
        }
    }
    return seen ? std::optional<U64>(total) : std::nullopt;
}

void write_stall_file(const Config& cfg, const std::string& before, const std::string& after) {
    const auto path = cfg.out_dir / ("run-" + std::to_string(cfg.run_index) + "-rocksdb-stalls.txt");
    std::ofstream out(path);
    out << "# before measured window\n" << before << "# after measured window\n" << after;
    out.close();
    if (!out) {
        throw std::runtime_error("cannot write " + path.string());
    }
}

void run(Store& store, const Config& cfg) {
    const Zipf zipf(cfg.workload.keys, cfg.workload.theta);
    const U64 sectors_start = sectors_written(cfg.drive_stat);
    const U64 warm_seed = Rng::stream(cfg.workload.seed ^ warmup_seed_salt, 0).state;
    const auto warmup = run_window(store, cfg, zipf, warm_seed, cfg.fixed_warmup_seconds);

    const auto tickers_before = store.tickers();
    const auto stalls_before = store.write_stall_stats();
    const auto sectors_before = sectors_written(cfg.drive_stat);
    const auto cpu_before = process_cpu_time();
    const auto result = run_window(store, cfg, zipf, cfg.workload.seed, cfg.seconds);
    const auto cpu_after = process_cpu_time();
    const auto tickers_after = store.tickers();
    const auto stalls_after = store.write_stall_stats();
    const auto sectors_after = sectors_written(cfg.drive_stat);
    store.close(false);
    const auto tickers_closed = store.tickers();
    const auto sectors_closed = sectors_written(cfg.drive_stat);

    // Calculate all deltas before emitting a successful report.
    const auto cpu = cpu_after.saturating_sub(cpu_before);
    const auto wal = delta(tickers_before.wal, tickers_after.wal);
    const auto flush = delta(tickers_before.flush, tickers_after.flush);
    const auto compact = delta(tickers_before.compact, tickers_after.compact);
    const auto stall_micros = delta(tickers_before.stall_micros, tickers_after.stall_micros);
    const auto shutdown_flush = delta(tickers_after.flush, tickers_closed.flush);
    const auto shutdown_compact = delta(tickers_after.compact, tickers_closed.compact);
    const auto events_before = parse_stall_events(stalls_before);
    const auto events_after = parse_stall_events(stalls_after);
    const std::optional<U64> stall_events =
        (events_before && events_after) ? std::optional<U64>(delta(*events_before, *events_after)) : std::nullopt;
    const auto warmup_bytes = delta(sectors_start, sectors_before, 512);
    const auto measured_bytes = delta(sectors_before, sectors_after, 512);
    const auto shutdown_bytes = delta(sectors_after, sectors_closed, 512);
    write_config(cfg);
    write_stall_file(cfg, stalls_before, stalls_after);

    std::cout << std::fixed << std::setprecision(0) << "ops_per_s=" << result.rate() << '\n'
              << "p50_us=" << result.hist.percentile(50) << '\n'
              << "p99_us=" << result.hist.percentile(99) << '\n'
              << "p999_us=" << result.hist.percentile(99.9) << '\n'
              << "ops=" << result.hist.count << '\n'
              << "requests=" << result.hist.count << '\n'
              << std::setprecision(6) << "elapsed_s=" << result.elapsed << '\n'
              << "hit_durable=" << result.hits << '\n'
              << "miss_durable=0\n"
              << "hit_rate_durable=" << (result.hits ? "1.0000" : "na") << '\n'
              << "err_full=0\nerr_corrupt=0\n"
              << "latency_over_100s=" << result.hist.over_max << '\n'
              << "cpu_user_s=" << format_micros_as_s(cpu.user_us) << '\n'
              << "cpu_sys_s=" << format_micros_as_s(cpu.sys_us) << '\n'
              << "cpu_s=" << format_micros_as_s(cpu.total_us()) << '\n'
              << "ops_per_cpu_s=" << format_ops_per_cpu_s(result.hist.count, cpu.total_us()) << '\n'
              << "warmup_elapsed_s=" << warmup.elapsed << '\n'
              << "wal_bytes_written=" << wal << '\n'
              << "flush_bytes_written=" << flush << '\n'
              << "compaction_bytes_written=" << compact << '\n'
              << "shutdown_flush_bytes_written=" << shutdown_flush << '\n'
              << "shutdown_compaction_bytes_written=" << shutdown_compact << '\n'
              << "rocksdb_stall_micros=" << stall_micros << '\n'
              << "write_stall_events=" << (stall_events ? std::to_string(*stall_events) : "na") << '\n'
              << "write_stall_stats_file=run-" << cfg.run_index << "-rocksdb-stalls.txt\n";
    print_windows("warmup", warmup, cfg.fixed_warmup_seconds);
    print_windows("measure", result, cfg.seconds);
    if (!cfg.drive_stat.empty()) {
        std::cout << "warmup_device_bytes_written=" << warmup_bytes << '\n'
                  << "measure_device_bytes_written=" << measured_bytes << '\n'
                  << "shutdown_device_bytes_written=" << shutdown_bytes << '\n';
    }
}

#endif  // H5_SELFTEST_ONLY

constexpr auto usage =
    "Usage:\n"
    "  h5_driver load --dir DIR --keys N [storage and record flags]\n"
    "  h5_driver run --dir DIR --keys N --workload A|B|C [storage, record and run flags]\n"
    "  h5_driver selftest [--seed N --stream N --window N --draws N --keys N --zipf X\n"
    "                      --key-id N --key-size N --value-size N]\n"
    "Record flags: --key-size N --value-size N\n"
    "Storage flags: --ram-budget BYTES --cache-size BYTES --write-buffer-size BYTES\n"
    "               --max-write-buffer-number N --max-background-jobs N --max-subcompactions N\n"
    "               --block-size 4096|8192|16384 --bloom-bits X --enable-pipelined-write 0|1\n"
    "Run flags: --seed N --zipf X --seconds S --fixed-warmup-seconds S\n"
    "           --conns N --drive-stat PATH --out-dir DIR --run-index N\n";

}  // namespace

int main(int argc, char** argv) {
    try {
        if (argc < 2 || std::string_view(argv[1]) == "--help") {
            std::cout << usage;
            return argc < 2 ? 1 : 0;
        }
        const std::string_view command = argv[1];
        if (command == "--version" && argc == 2) {
            std::cout << "v11.14.0 (3f56cbf410d680da46af16e6f19ab10da52be2f5)\n";
            return 0;
        }
        Flags flags(argc, argv);
        if (command == "selftest") {
            selftest(flags);
#ifndef H5_SELFTEST_ONLY
        } else if (command == "load" || command == "run") {
            const bool load = command == "load";
            const Config cfg(flags, load);
            Store store(cfg, load);
            if (load) {
                store.load(cfg.workload);
                store.close(true);
                std::cout << "filled=" << cfg.workload.keys << '\n';
            } else {
                run(store, cfg);
            }
#endif
        } else {
            throw std::runtime_error("unknown subcommand " + std::string(command));
        }
        return std::cout.flush() ? 0 : 1;
    } catch (const std::exception& error) {
        std::cerr << "h5_driver: " << error.what() << '\n';
        return 1;
    }
}
