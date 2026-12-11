package ebony

import "time"

// nowNanos 便于在测试里做细粒度计时。
func nowNanos() int64 { return time.Now().UnixNano() }
