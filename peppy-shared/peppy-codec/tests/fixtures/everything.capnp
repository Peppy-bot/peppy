@0xab8139ad06582def;

struct Message {
  flag @0 :Bool;
  label @1 :Text;
  blob @2 :Data;
  stamp @3 :Timestamp;
  tiny @4 :UInt8;
  small @5 :UInt16;
  medium @6 :UInt32;
  big @7 :UInt64;
  tinySigned @8 :Int8;
  smallSigned @9 :Int16;
  mediumSigned @10 :Int32;
  bigSigned @11 :Int64;
  ratio @12 :Float32;
  precise @13 :Float64;
  note @14 :Text;
  attachment @15 :Data;
  seenAt @16 :Timestamp;
  maxEffort @17 :OptionalFloat64;
  retries @18 :OptionalUInt32;
  armed @19 :OptionalBool;
  checksum @20 :Data;
  pixels @21 :Data;
  gains @22 :List(Float32);
  offsets @23 :List(Int16);
  flags @24 :List(Bool);
  counters @25 :List(UInt64);
  deltas @26 :List(Int64);
  weights @27 :List(Float64);
  tags @28 :List(Text);
  chunks @29 :List(Data);
  pose @30 :PoseStruct;
  profile @31 :ProfileStruct;
  samples @32 :List(SamplesStruct);
  maybePose @33 :MaybePoseStruct;
  maybeTags @34 :List(Text);

  struct PoseStruct {
    xM @0 :Float64;
    yM @1 :Float64;
    frame @2 :Text;
    orientation @3 :List(Float64);
    yaw @4 :OptionalFloat64;
  }
  struct ProfileStruct {
    gamma @0 :Float64;
    whiteBalance @1 :WhiteBalanceStruct;

    struct WhiteBalanceStruct {
      red @0 :Float32;
      blue @1 :Float32;
    }
  }
  struct SamplesStruct {
    offset @0 :Int16;
    value @1 :Float64;
    label @2 :Text;
    takenAt @3 :Timestamp;
    history @4 :List(UInt32);
    checkedAt @5 :Timestamp;
    attempts @6 :OptionalUInt32;
    valid @7 :OptionalBool;
  }
  struct MaybePoseStruct {
    xM @0 :Float64;
  }
}

struct Timestamp {
  sec @0 :Int64;
  nsec @1 :UInt32;
}

struct OptionalFloat64 {
  value @0 :Float64;
}

struct OptionalUInt32 {
  value @0 :UInt32;
}

struct OptionalBool {
  value @0 :Bool;
}
