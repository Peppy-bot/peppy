from tools import arm_media


def test_the_clip_of_the_work_starts_and_ends_on_the_two_pictures_of_the_table():
    clip = arm_media.CLIPS["clear"]
    first, last = arm_media.STILLS["table_full"], arm_media.STILLS["table_clear"]

    assert (clip[0].task, clip[0].seconds, clip[0].angle) == (first.task, first.seconds, first.angle)
    assert (clip[-1].task, clip[-1].seconds, clip[-1].angle) == (last.task, last.seconds, last.angle)


def test_the_arm_turns_one_way_and_stops_at_the_angle_of_the_landing_page():
    angles = [shot.angle for shot in arm_media.CLIPS["turn"]]

    assert angles[0] == arm_media.HOME_ANGLE + arm_media.TURN_DEGREES
    assert angles[-1] == arm_media.HOME_ANGLE
    assert angles == sorted(angles, reverse=True)


def test_the_arm_never_turns_to_the_angles_where_its_cart_reflects_a_light():
    assert max(shot.angle for shot in arm_media.CLIPS["turn"]) <= 390 - 25


def test_each_picture_has_a_file_of_its_own_and_the_same_width():
    shots = [shot for clip in arm_media.CLIPS.values() for shot in clip] + list(arm_media.STILLS.values())

    assert len({shot.file for shot in shots}) == len(shots)
    assert {shot.width for shot in shots} == {arm_media.WIDTH}
