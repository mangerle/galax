/// 进程级指标采集器(CPU/内存/FD):metrics 页面依赖 process_* 指标,
/// 不注册则永远为 0。默认 registry 注册一次(重复注册会报错)。
pub(super) fn register_process_collector() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            // prometheus 0.13 无 for_self,按本进程 pid 构造;空命名空间使
            // 指标名保持 process_cpu_seconds_total 等(metrics 页面按此名解析)。
            let collector = prometheus::process_collector::ProcessCollector::new(
                std::process::id() as i32,
                String::new(),
            );
            if let Err(e) = prometheus::default_registry().register(Box::new(collector)) {
                log::warn!("Linux 进程级指标采集器注册失败: {:?}", e);
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            if let Ok(collector) = non_linux_process_collector::NonLinuxProcessCollector::new() {
                if let Err(e) = prometheus::default_registry().register(Box::new(collector)) {
                    log::warn!("进程级指标采集器注册失败: {:?}", e);
                } else {
                    log::info!("进程级指标采集器(sysinfo)注册成功");
                }
            }
        }
    });
}

#[cfg(not(target_os = "linux"))]
mod non_linux_process_collector {
    use prometheus::core::{Collector, Desc};
    use prometheus::proto::MetricFamily;
    use prometheus::{Gauge, Opts};
    use std::sync::Mutex;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

    pub struct NonLinuxProcessCollector {
        cpu_total: Gauge,
        resident_memory: Gauge,
        virtual_memory: Gauge,
        descs: Vec<Desc>,
        sys: Mutex<System>,
        pid: Pid,
    }

    impl NonLinuxProcessCollector {
        pub fn new() -> Result<Self, prometheus::Error> {
            let cpu_total = Gauge::with_opts(Opts::new(
                "process_cpu_seconds_total",
                "Total user and system CPU time spent in seconds.",
            ))?;
            let resident_memory = Gauge::with_opts(Opts::new(
                "process_resident_memory_bytes",
                "Resident memory size in bytes.",
            ))?;
            let virtual_memory = Gauge::with_opts(Opts::new(
                "process_virtual_memory_bytes",
                "Virtual memory size in bytes.",
            ))?;

            let mut descs = Vec::new();
            descs.extend(cpu_total.desc().into_iter().cloned());
            descs.extend(resident_memory.desc().into_iter().cloned());
            descs.extend(virtual_memory.desc().into_iter().cloned());

            let pid = Pid::from_u32(std::process::id());
            let mut sys = System::new()
                .map_err(|e| prometheus::Error::Msg(format!("初始化进程采集器失败: {e:?}")))?;
            sys.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[pid]),
                true,
                ProcessRefreshKind::nothing().with_memory().with_cpu(),
            );

            Ok(Self {
                cpu_total,
                resident_memory,
                virtual_memory,
                descs,
                sys: Mutex::new(sys),
                pid,
            })
        }

        fn update_metrics(&self) {
            if let Ok(mut sys) = self.sys.lock() {
                sys.refresh_processes_specifics(
                    ProcessesToUpdate::Some(&[self.pid]),
                    true,
                    ProcessRefreshKind::nothing().with_memory().with_cpu(),
                );
                if let Some(process) = sys.process(self.pid) {
                    self.resident_memory.set(process.memory() as f64);
                    self.virtual_memory.set(process.virtual_memory() as f64);
                    // accumulated_cpu_time 返回毫秒级累计 CPU 耗时，转换为秒以对齐 process_cpu_seconds_total 语义。
                    self.cpu_total
                        .set(process.accumulated_cpu_time() as f64 / 1000.0);
                }
            }
        }
    }

    impl Collector for NonLinuxProcessCollector {
        fn desc(&self) -> Vec<&Desc> {
            self.descs.iter().collect()
        }

        fn collect(&self) -> Vec<MetricFamily> {
            self.update_metrics();
            let mut mfs = Vec::new();
            mfs.extend(self.cpu_total.collect());
            mfs.extend(self.resident_memory.collect());
            mfs.extend(self.virtual_memory.collect());
            mfs
        }
    }
}
