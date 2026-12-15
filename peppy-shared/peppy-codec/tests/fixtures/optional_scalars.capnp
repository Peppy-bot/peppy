@0xf2f6894ee2eb81cf;

struct Message {
  label @0 :Text;
  flag @1 :OptionalBool;
  tiny @2 :OptionalUInt8;
  small @3 :OptionalUInt16;
  medium @4 :OptionalUInt32;
  big @5 :OptionalUInt64;
  tinySigned @6 :OptionalInt8;
  smallSigned @7 :OptionalInt16;
  mediumSigned @8 :OptionalInt32;
  bigSigned @9 :OptionalInt64;
  ratio @10 :OptionalFloat32;
  precise @11 :OptionalFloat64;
  pose @12 :PoseStruct;
  samples @13 :List(SamplesStruct);
  maybePose @14 :MaybePoseStruct;
  maybeTrack @15 :MaybeTrackStruct;
  optionalFloat64 @16 :OptionalFloat64Struct;

  struct PoseStruct {
    xM @0 :Float64;
    yaw @1 :OptionalFloat64;
    armed @2 :OptionalBool;
    optionalBool @3 :OptionalBoolStruct;

    struct OptionalBoolStruct {
      value @0 :Bool;
    }
  }
  struct SamplesStruct {
    value @0 :Float64;
    attempts @1 :OptionalUInt32;
  }
  struct MaybePoseStruct {
    yaw @0 :OptionalFloat64;
    armed @1 :OptionalBool;
  }
  struct MaybeTrackStruct {
    points @0 :List(PointsStruct);

    struct PointsStruct {
      xM @0 :Float64;
      attempts @1 :OptionalUInt32;
    }
  }
  struct OptionalFloat64Struct {
    value @0 :Float64;
  }
}

struct OptionalBool {
  value @0 :Bool;
}

struct OptionalUInt8 {
  value @0 :UInt8;
}

struct OptionalUInt16 {
  value @0 :UInt16;
}

struct OptionalUInt32 {
  value @0 :UInt32;
}

struct OptionalUInt64 {
  value @0 :UInt64;
}

struct OptionalInt8 {
  value @0 :Int8;
}

struct OptionalInt16 {
  value @0 :Int16;
}

struct OptionalInt32 {
  value @0 :Int32;
}

struct OptionalInt64 {
  value @0 :Int64;
}

struct OptionalFloat32 {
  value @0 :Float32;
}

struct OptionalFloat64 {
  value @0 :Float64;
}
